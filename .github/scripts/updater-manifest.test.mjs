/**
 * Integration tests for updater-manifest-core, validate-updater-manifest CLI,
 * and release-workflow-core (update-pipeline-fixes U3).
 *
 * Run with:
 *   node --test .github/scripts/updater-manifest.test.mjs
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import {
  assetNameFromUrl,
  compareSemver,
  generateUpdaterManifest,
  normalizeVersion,
  parseMinisignPublicKey,
  parseSemver,
  shouldMarkLatest,
  validateUpdaterManifest,
  verifyMinisignSignature,
} from "./updater-manifest-core.mjs";
import {
  dedupeAndCreateDraftRelease,
  publishVerifiedRelease,
  resolveReleaseTag,
  uploadAssetsAndBuildManifest,
  verifyCheckoutVersions,
} from "./release-workflow-core.mjs";

const VERSION = "v0.18.3";
const REPO = "cortexuvula/taildrop-gui";

/** Generate an ephemeral Ed25519 minisign keypair + signer for real crypto tests. */
function makeMinisignTestKeypair(keyIdHex = "0102030405060708") {
  const { publicKey, privateKey } = crypto.generateKeyPairSync("ed25519");
  const spkiDer = publicKey.export({ format: "der", type: "spki" });
  const rawPub = spkiDer.subarray(spkiDer.length - 32);
  const keyId = Buffer.from(keyIdHex, "hex");
  const pubRawBlock = Buffer.concat([Buffer.from("Ed", "ascii"), keyId, rawPub]);
  const pubText = `untrusted comment: minisign public key: ${keyIdHex.toUpperCase()}\n${pubRawBlock.toString("base64")}\n`;
  const pubkeyBase64 = Buffer.from(pubText, "utf8").toString("base64");

  function sign(bytes, { prehashed = true, trustedComment = "timestamp:1700000000\tfile:test" } = {}) {
    const alg = Buffer.from(prehashed ? "ED" : "Ed", "ascii");
    const payload = prehashed
      ? crypto.createHash("blake2b512").update(bytes).digest()
      : Buffer.from(bytes);
    const sigBytes = crypto.sign(null, payload, privateKey);
    const sigBlock = Buffer.concat([alg, keyId, sigBytes]);
    const globalPayload = Buffer.concat([sigBytes, Buffer.from(trustedComment, "utf8")]);
    const globalSig = crypto.sign(null, globalPayload, privateKey);
    const rawSigText = [
      "untrusted comment: signature from taildrop test key",
      sigBlock.toString("base64"),
      `trusted comment: ${trustedComment}`,
      globalSig.toString("base64"),
    ].join("\n") + "\n";
    return {
      rawSigText,
      base64Sig: Buffer.from(rawSigText, "utf8").toString("base64"),
    };
  }

  return { pubkeyBase64, keyIdHex, sign };
}

function buildSignedFixtureSet({ tag = VERSION, version = "0.18.3", keypair = makeMinisignTestKeypair() } = {}) {
  const artifacts = {
    "TailDrop_universal.app.tar.gz": Buffer.from("macos-universal-archive-bytes"),
    [`TailDrop_${version}_amd64.AppImage`]: Buffer.from("linux-appimage-bytes"),
    [`TailDrop_${version}_x64-setup.exe`]: Buffer.from("windows-nsis-setup-bytes"),
    [`TailDrop_${version}_x64_en-US.msi`]: Buffer.from("windows-msi-bytes"),
    [`TailDrop_${version}_amd64.deb`]: Buffer.from("linux-deb-bytes"),
    [`TailDrop-${version}-1.x86_64.rpm`]: Buffer.from("linux-rpm-bytes"),
  };
  const sigContentsByName = {};
  const uploadedAssets = [];
  let nextId = 100;
  for (const [name, bytes] of Object.entries(artifacts)) {
    const { rawSigText } = keypair.sign(bytes, { prehashed: true });
    sigContentsByName[`${name}.sig`] = rawSigText;
    uploadedAssets.push({
      id: nextId++,
      name,
      browser_download_url: `https://github.com/${REPO}/releases/download/${tag}/${encodeURIComponent(name)}`,
    });
    uploadedAssets.push({
      id: nextId++,
      name: `${name}.sig`,
      browser_download_url: `https://github.com/${REPO}/releases/download/${tag}/${encodeURIComponent(name + ".sig")}`,
    });
  }
  const manifest = generateUpdaterManifest({
    version: tag,
    tag,
    uploadedAssets,
    sigContentsByName,
    pubDate: "2026-12-16T00:00:00Z",
    notes: `TailDrop ${tag}`,
  });
  return { keypair, artifacts, sigContentsByName, uploadedAssets, manifest };
}

// ─── Core manifest, URL, metadata, and cryptographic tests ───────────────────

test("production tauri.conf.json pubkey parses cleanly as minisign Ed25519 key", () => {
  const conf = JSON.parse(readFileSync(resolve("src-tauri/tauri.conf.json"), "utf8"));
  const parsed = parseMinisignPublicKey(conf.plugins.updater.pubkey);
  assert.equal(parsed.pubBytes.length, 32);
  assert.equal(parsed.keyIdHex.length, 16);
});

test("minisign cryptographic verification passes for ED (prehashed) & Ed (legacy) and rejects tampering/wrong key", () => {
  const kp1 = makeMinisignTestKeypair("1122334455667788");
  const kp2 = makeMinisignTestKeypair("8877665544332211");
  const bytes = Buffer.from("authentic-release-binary");

  const sigED = kp1.sign(bytes, { prehashed: true });
  assert.equal(
    verifyMinisignSignature({ artifactBytes: bytes, signatureText: sigED.base64Sig, pubkeyBase64: kp1.pubkeyBase64 }).ok,
    true,
  );
  assert.equal(
    verifyMinisignSignature({ artifactBytes: bytes, signatureText: sigED.rawSigText, pubkeyBase64: kp1.pubkeyBase64 }).ok,
    true,
  );

  const sigEd = kp1.sign(bytes, { prehashed: false });
  assert.equal(
    verifyMinisignSignature({ artifactBytes: bytes, signatureText: sigEd.base64Sig, pubkeyBase64: kp1.pubkeyBase64 }).ok,
    true,
  );

  // Tampered artifact bytes fail closed.
  const tampered = verifyMinisignSignature({
    artifactBytes: Buffer.from("tampered-release-binary"),
    signatureText: sigED.base64Sig,
    pubkeyBase64: kp1.pubkeyBase64,
  });
  assert.equal(tampered.ok, false);

  // Wrong public key fails closed with key ID mismatch.
  const wrongKey = verifyMinisignSignature({
    artifactBytes: bytes,
    signatureText: sigED.base64Sig,
    pubkeyBase64: kp2.pubkeyBase64,
  });
  assert.equal(wrongKey.ok, false);
  assert.match(wrongKey.error, /key ID mismatch/i);

  // Non-empty garbage string fails closed (#21).
  const garbage = verifyMinisignSignature({
    artifactBytes: bytes,
    signatureText: "not-a-real-signature",
    pubkeyBase64: kp1.pubkeyBase64,
  });
  assert.equal(garbage.ok, false);
});

test("complete generated manifest passes full cryptographic & canonical-URL validation", () => {
  const { keypair, artifacts, sigContentsByName, uploadedAssets, manifest } = buildSignedFixtureSet();
  const res = validateUpdaterManifest({
    manifest,
    expectedVersion: VERSION,
    expectedRepo: REPO,
    expectedTag: VERSION,
    releaseAssets: uploadedAssets,
    sidecarSignatures: sigContentsByName,
    artifactBytesByName: artifacts,
    pubkeyBase64: keypair.pubkeyBase64,
    requireCryptographicVerification: true,
  });
  assert.equal(res.ok, true, `expected pass, got: ${JSON.stringify(res.errors)}`);
  assert.deepEqual(res.errors, []);
  // Covers installer-specific keys alongside classic keys.
  assert.ok(manifest.platforms["windows-x86_64-nsis"]);
  assert.ok(manifest.platforms["windows-x86_64-msi"]);
  assert.ok(manifest.platforms["linux-x86_64-appimage"]);
  assert.ok(manifest.platforms["darwin-aarch64-app"]);
});

test("crypto validation refuses missing sidecar observations and raw manifest signatures", () => {
  const { keypair, artifacts, sigContentsByName, uploadedAssets, manifest } = buildSignedFixtureSet();
  const options = {
    manifest, expectedVersion: VERSION, expectedRepo: REPO, expectedTag: VERSION,
    releaseAssets: uploadedAssets, artifactBytesByName: artifacts, pubkeyBase64: keypair.pubkeyBase64,
    requireCryptographicVerification: true,
  };
  assert.equal(validateUpdaterManifest(options).ok, false);
  const rawManifest = structuredClone(manifest);
  rawManifest.platforms["linux-x86_64"].signature = sigContentsByName["TailDrop_0.18.3_amd64.AppImage.sig"];
  assert.equal(validateUpdaterManifest({ ...options, manifest: rawManifest, sidecarSignatures: sigContentsByName }).ok, false);
});

test("#6 & #22: refuses floating releases/latest/download URLs, non-HTTPS, wrong repo/tag, and wrong package type", () => {
  const { keypair, artifacts, sigContentsByName, uploadedAssets, manifest } = buildSignedFixtureSet();

  // Floating URL fails closed even without assetNames.
  const floating = structuredClone(manifest);
  floating.platforms["linux-x86_64"].url =
    `https://github.com/${REPO}/releases/latest/download/TailDrop_0.18.3_amd64.AppImage`;
  const rFloat = validateUpdaterManifest({ manifest: floating, expectedVersion: VERSION });
  assert.equal(rFloat.ok, false);
  assert.ok(rFloat.errors.some((e) => e.includes("floating")));

  // Wrong package extension for linux-x86_64 (e.g., .deb under AppImage target, #2/#22).
  const wrongPkg = structuredClone(manifest);
  wrongPkg.platforms["linux-x86_64"].url =
    `https://github.com/${REPO}/releases/download/${VERSION}/TailDrop_0.18.3_amd64.deb`;
  const rPkg = validateUpdaterManifest({
    manifest: wrongPkg,
    expectedVersion: VERSION,
    expectedRepo: REPO,
    expectedTag: VERSION,
    releaseAssets: uploadedAssets,
  });
  assert.equal(rPkg.ok, false);
  assert.ok(rPkg.errors.some((e) => e.includes("expected package type")));

  // Unparseable URL fails closed even when assetNames is omitted (#22).
  const badUrl = structuredClone(manifest);
  badUrl.platforms["darwin-aarch64"].url = "not a url";
  const rBad = validateUpdaterManifest({ manifest: badUrl, expectedVersion: VERSION });
  assert.equal(rBad.ok, false);
  assert.ok(rBad.errors.some((e) => e.includes("unparseable url")));

  // Wrong host/repo fails canonical binding (#22).
  const evilHost = structuredClone(manifest);
  evilHost.platforms["windows-x86_64"].url =
    `https://evil.example/${REPO}/releases/download/${VERSION}/TailDrop_0.18.3_x64-setup.exe`;
  const rHost = validateUpdaterManifest({
    manifest: evilHost,
    expectedVersion: VERSION,
    expectedRepo: REPO,
    expectedTag: VERSION,
    releaseAssets: uploadedAssets,
    sidecarSignatures: sigContentsByName,
    artifactBytesByName: artifacts,
    pubkeyBase64: keypair.pubkeyBase64,
    requireCryptographicVerification: true,
  });
  assert.equal(rHost.ok, false);
  assert.ok(rHost.errors.some((e) => e.includes("does not match github.com")));
});

test("#20: validates extra installer-specific platform keys and top-level notes / RFC3339 pub_date", () => {
  const { manifest } = buildSignedFixtureSet();

  const badExtra = structuredClone(manifest);
  badExtra.platforms["windows-x86_64-nsis"] = { url: "http://insecure/foo.exe", signature: "" };
  badExtra.notes = 12345;
  badExtra.pub_date = "not-a-timestamp";
  const res = validateUpdaterManifest({ manifest: badExtra, expectedVersion: VERSION });
  assert.equal(res.ok, false);
  assert.ok(res.errors.some((e) => e.includes("windows-x86_64-nsis")));
  assert.ok(res.errors.some((e) => e.includes("manifest.notes")));
  assert.ok(res.errors.some((e) => e.includes("manifest.pub_date")));
  for (const pub_date of ["2026-02-31T00:00:00Z", "2026-04-31T00:00:00Z", "2026-01-01T24:00:00Z"]) {
    const invalidDate = validateUpdaterManifest({ manifest: { ...manifest, pub_date }, expectedVersion: VERSION });
    assert.equal(invalidDate.ok, false, `native updater rejects ${pub_date}`);
  }
});

test("CLI validate-updater-manifest.mjs passes on valid signed dir and exits 1 on tampered artifact", () => {
  const dir = mkdtempSync(join(tmpdir(), "taildrop-manifest-cli-"));
  try {
    const { keypair, artifacts, sigContentsByName, uploadedAssets, manifest } = buildSignedFixtureSet();
    for (const [name, bytes] of Object.entries(artifacts)) {
      writeFileSync(join(dir, name), bytes);
      writeFileSync(join(dir, `${name}.sig`), sigContentsByName[`${name}.sig`]);
    }
    const manifestPath = join(dir, "latest.json");
    const metaPath = join(dir, "assets-meta.json");
    const confPath = join(dir, "tauri.conf.json");
    writeFileSync(manifestPath, JSON.stringify(manifest, null, 2));
    writeFileSync(metaPath, JSON.stringify(uploadedAssets, null, 2));
    writeFileSync(confPath, JSON.stringify({ plugins: { updater: { pubkey: keypair.pubkeyBase64 } } }));

    const out = execFileSync(
      process.execPath,
      [
        resolve(".github/scripts/validate-updater-manifest.mjs"),
        "--manifest", manifestPath,
        "--version", VERSION,
        "--tag", VERSION,
        "--repo", REPO,
        "--assets-meta", metaPath,
        "--artifacts-dir", dir,
        "--tauri-conf", confPath,
      ],
      { encoding: "utf8" },
    );
    assert.match(out, /validation passed/);

    // Tamper Linux AppImage bytes -> CLI MUST exit non-zero!
    writeFileSync(join(dir, "TailDrop_0.18.3_amd64.AppImage"), Buffer.from("corrupted-bytes"));
    assert.throws(
      () =>
        execFileSync(
          process.execPath,
          [
            resolve(".github/scripts/validate-updater-manifest.mjs"),
            "--manifest", manifestPath,
            "--version", VERSION,
            "--tag", VERSION,
            "--repo", REPO,
            "--assets-meta", metaPath,
            "--artifacts-dir", dir,
            "--tauri-conf", confPath,
          ],
          { encoding: "utf8", stdio: "pipe" },
        ),
      /signature verification failed/,
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// ─── SemVer & release-workflow-core end-to-end integration tests ─────────────

test("#5 & #23: SemVer parser, comparator, and shouldMarkLatest handle prereleases and historical backports", () => {
  assert.equal(parseSemver("v0.18.3-rc.1").isPrerelease, true);
  assert.equal(parseSemver("v0.18.3").isPrerelease, false);
  assert.equal(parseSemver("v0.01.0"), null);
  assert.ok(compareSemver("v0.18.3", "v0.18.3-rc.1") > 0);
  assert.ok(compareSemver("v0.18.3-rc.2", "v0.18.3-rc.1") > 0);

  assert.equal(shouldMarkLatest({ candidateTag: "v0.19.0", existingStableTags: ["v0.18.2", "v0.18.1"] }), true);
  assert.equal(shouldMarkLatest({ candidateTag: "v0.19.0-rc.1", existingStableTags: ["v0.18.2"] }), false);
  assert.equal(shouldMarkLatest({ candidateTag: "v0.18.1", existingStableTags: ["v0.18.2"] }), false);
  assert.equal(normalizeVersion("v0.18.3"), "0.18.3");
  assert.equal(
    assetNameFromUrl("https://github.com/o/r/releases/download/v1.0.0/My%20App.tar.gz?x=1"),
    "My App.tar.gz",
  );
});

test("#4, #5, #15, #17, #18, #19, #21, #23: full release-workflow-core lifecycle with faked GitHub API", async () => {
  const commitSha = "a".repeat(40);
  const tagObjSha = "b".repeat(40);
  const { keypair, artifacts, sigContentsByName } = buildSignedFixtureSet({ tag: VERSION, version: "0.18.3" });

  // Fake GitHub REST backend spanning >100 releases to test pagination (#15).
  let nextReleaseId = 500;
  let nextAssetId = 900;
  const releases = [
    ...Array.from({ length: 105 }, (_, i) => ({
      id: 100 + i,
      tag_name: `v0.1.${i}`,
      draft: false,
      prerelease: false,
    })),
    { id: 400, tag_name: "v0.18.2", draft: false, prerelease: false },
    { id: 401, tag_name: VERSION, draft: true, prerelease: false }, // stale draft on page 2!
  ];
  const assetsByRelease = new Map([
    [401, [{ id: 1, name: "stale-old-universal.app.tar.gz" }]],
  ]);
  const deletedReleases = [];
  const deletedAssets = [];
  const updateReleaseCalls = [];
  const createReleaseCalls = [];
  let tagPointsTo = commitSha;

  const github = {
    rest: {
      git: {
        getRef: async ({ ref }) => {
          if (ref === `tags/${VERSION}` || ref === "tags/v0.19.0-rc.1") {
            return { data: { object: { type: "tag", sha: tagObjSha } } };
          }
          const err = new Error("Not Found");
          err.status = 404;
          throw err;
        },
        getTag: async ({ tag_sha }) => {
          assert.equal(tag_sha, tagObjSha);
          return { data: { object: { type: "commit", sha: tagPointsTo } } };
        },
      },
      repos: {
        listReleases: async ({ per_page, page }) => {
          const start = (page - 1) * per_page;
          return { data: releases.slice(start, start + per_page) };
        },
        getRelease: async ({ release_id }) => {
          const found = releases.find((r) => r.id === release_id);
          if (!found) throw new Error(`release ${release_id} not found`);
          return { data: found };
        },
        deleteRelease: async ({ release_id }) => {
          deletedReleases.push(release_id);
          const idx = releases.findIndex((r) => r.id === release_id);
          if (idx >= 0) releases.splice(idx, 1);
        },
        createRelease: async (params) => {
          createReleaseCalls.push(params);
          const rel = { id: nextReleaseId++, ...params };
          releases.push(rel);
          assetsByRelease.set(rel.id, []);
          return { data: rel };
        },
        listReleaseAssets: async ({ release_id, per_page, page }) => {
          const list = assetsByRelease.get(release_id) ?? [];
          const start = (page - 1) * per_page;
          return { data: list.slice(start, start + per_page) };
        },
        deleteReleaseAsset: async ({ asset_id }) => {
          deletedAssets.push(asset_id);
          for (const [rid, list] of assetsByRelease) {
            assetsByRelease.set(rid, list.filter((a) => a.id !== asset_id));
          }
        },
        uploadReleaseAsset: async ({ release_id, name, data }) => {
          const rel = releases.find((r) => r.id === release_id);
          const asset = {
            id: nextAssetId++,
            name,
            bytes: Buffer.from(data),
            browser_download_url: `https://github.com/${REPO}/releases/download/untagged-draft123/${encodeURIComponent(name)}`,
          };
          assetsByRelease.get(release_id).push(asset);
          return { data: asset };
        },
        updateRelease: async (params) => {
          updateReleaseCalls.push(params);
          const rel = releases.find((r) => r.id === params.release_id);
          Object.assign(rel, {
            draft: params.draft,
            prerelease: params.prerelease,
            html_url: `https://github.com/${REPO}/releases/tag/${rel.tag_name}`,
          });
          return { data: rel };
        },
      },
    },
  };

  // #4: missing tag fails closed.
  await assert.rejects(
    resolveReleaseTag({
      github,
      owner: "cortexuvula",
      repo: "taildrop-gui",
      eventName: "workflow_dispatch",
      dispatchVersion: "v9.9.9",
    }),
    /does not exist/,
  );

  // #4: workflow_dispatch peels annotated tag to exact commit SHA.
  const resolved = await resolveReleaseTag({
    github,
    owner: "cortexuvula",
    repo: "taildrop-gui",
    eventName: "workflow_dispatch",
    dispatchVersion: VERSION,
  });
  assert.equal(resolved.commitSha, commitSha);
  assert.equal(resolved.isPrerelease, false);

  // #4: checkout version mismatch fails closed.
  assert.throws(
    () =>
      verifyCheckoutVersions({
        tag: VERSION,
        packageJson: { version: "0.18.2" },
        cargoTomlText: '[package]\nname = "taildrop-gui"\nversion = "0.18.3"\n',
        tauriConfJson: { version: "0.18.3" },
      }),
    /package\.json version/,
  );

  // #15: paginated dedupe finds & deletes draft 401 on page 2 and binds target_commitish (#4).
  const created = await dedupeAndCreateDraftRelease({
    github,
    owner: "cortexuvula",
    repo: "taildrop-gui",
    tag: VERSION,
    commitSha,
    isPrerelease: false,
  });
  assert.deepEqual(created.deletedDraftIds, [401]);
  assert.equal(createReleaseCalls[0].target_commitish, commitSha);
  assert.equal(createReleaseCalls[0].prerelease, false);

  // Seed a stale asset on the new draft to prove serialized upload wipes stale entries (#18).
  assetsByRelease.get(created.releaseId).push({ id: 777, name: "stale-universal.app.tar.gz" });

  // #6, #17, #18, #20, #21, #22: upload assets, generate tag-pinned latest.json, verify cryptographically.
  const fileMap = new Map();
  const localFiles = [];
  for (const [name, bytes] of Object.entries(artifacts)) {
    fileMap.set(`/build/${name}`, bytes);
    localFiles.push(`/build/${name}`);
    fileMap.set(`/build/${name}.sig`, Buffer.from(sigContentsByName[`${name}.sig`], "utf8"));
    localFiles.push(`/build/${name}.sig`);
  }
  const uploaded = await uploadAssetsAndBuildManifest({
    github,
    owner: "cortexuvula",
    repo: "taildrop-gui",
    releaseId: created.releaseId,
    tag: VERSION,
    localFiles,
    tauriConfJson: { plugins: { updater: { pubkey: keypair.pubkeyBase64 } } },
    readFile: (p) => fileMap.get(p),
  });
  assert.ok(deletedAssets.includes(777));
  assert.ok(uploaded.manifest.platforms["darwin-aarch64"].url.includes(`/releases/download/${VERSION}/`));
  assert.ok(!uploaded.manifest.platforms["darwin-aarch64"].url.includes("/releases/latest/download/"));

  // #4: tag moved before publish -> refused!
  tagPointsTo = "c".repeat(40);
  await assert.rejects(
    publishVerifiedRelease({
      github,
      owner: "cortexuvula",
      repo: "taildrop-gui",
      releaseId: created.releaseId,
      tag: VERSION,
      expectedCommitSha: commitSha,
    }),
    /Tag "v0\.18\.3" moved/,
  );
  tagPointsTo = commitSha;

  // #23: publish promotes v0.18.3 over v0.18.2 with make_latest="true".
  const pub = await publishVerifiedRelease({
    github,
    owner: "cortexuvula",
    repo: "taildrop-gui",
    releaseId: created.releaseId,
    tag: VERSION,
    expectedCommitSha: commitSha,
  });
  assert.equal(pub.makeLatest, true);
  assert.equal(updateReleaseCalls.at(-1).make_latest, "true");
  assert.equal(updateReleaseCalls.at(-1).prerelease, false);

  // #19: rerunning upload against the now-published release MUST fail closed!
  await assert.rejects(
    uploadAssetsAndBuildManifest({
      github,
      owner: "cortexuvula",
      repo: "taildrop-gui",
      releaseId: created.releaseId,
      tag: VERSION,
      localFiles,
      tauriConfJson: { plugins: { updater: { pubkey: keypair.pubkeyBase64 } } },
      readFile: (p) => fileMap.get(p),
    }),
    /already published/,
  );

  // #5: prerelease tag sets prerelease:true and make_latest:"false".
  const preRes = await resolveReleaseTag({
    github,
    owner: "cortexuvula",
    repo: "taildrop-gui",
    eventName: "push",
    githubRef: "refs/tags/v0.19.0-rc.1",
  });
  assert.equal(preRes.isPrerelease, true);
  const preDraft = await dedupeAndCreateDraftRelease({
    github,
    owner: "cortexuvula",
    repo: "taildrop-gui",
    tag: "v0.19.0-rc.1",
    commitSha,
    isPrerelease: preRes.isPrerelease,
  });
  assert.equal(createReleaseCalls.at(-1).prerelease, true);
  const prePub = await publishVerifiedRelease({
    github,
    owner: "cortexuvula",
    repo: "taildrop-gui",
    releaseId: preDraft.releaseId,
    tag: "v0.19.0-rc.1",
    expectedCommitSha: commitSha,
  });
  assert.equal(prePub.prerelease, true);
  assert.equal(prePub.makeLatest, false);
  assert.equal(updateReleaseCalls.at(-1).make_latest, "false");
});
