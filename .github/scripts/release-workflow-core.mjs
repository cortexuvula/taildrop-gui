/**
 * Production release orchestration core invoked by `.github/workflows/release.yml`
 * (update-pipeline-fixes: Findings #4, #5, #6, #15, #17, #18, #19, #20, #21, #22, #23).
 *
 * Every GitHub REST API / git-ref boundary is injected via `github`, allowing
 * full end-to-end integration tests of the real workflow logic without mutating
 * live releases.
 */
import { readFileSync } from "node:fs";
import { basename } from "node:path";
import {
  generateUpdaterManifest,
  normalizeVersion,
  parseSemver,
  shouldMarkLatest,
  validateUpdaterManifest,
} from "./updater-manifest-core.mjs";

/**
 * Resolve and peel an existing git tag (`refs/tags/<tag>`) to its commit SHA
 * (Finding #4). Refuses absent tags, non-SemVer tags, or mismatched SHAs.
 */
export async function resolveReleaseTag({
  github,
  owner,
  repo,
  eventName,
  githubRef = "",
  dispatchVersion = "",
  expectedCommitSha = null,
}) {
  const rawTag =
    eventName === "workflow_dispatch"
      ? String(dispatchVersion).trim()
      : String(githubRef).replace(/^refs\/tags\//, "").trim();

  if (!rawTag.startsWith("v")) {
    throw new Error(`Invalid version tag "${rawTag}" (must start with "v", e.g. v0.18.3)`);
  }
  const parsed = parseSemver(rawTag);
  if (!parsed) {
    throw new Error(`Invalid SemVer tag "${rawTag}" (expected vX.Y.Z or vX.Y.Z-prerelease)`);
  }
  if (parsed.build) {
    throw new Error(
      `Invalid SemVer tag "${rawTag}": build metadata ("+${parsed.build}") is not supported because GitHub Releases normalizes "+" in uploaded asset filenames`,
    );
  }

  let refObj;
  try {
    const res = await github.rest.git.getRef({ owner, repo, ref: `tags/${rawTag}` });
    const data = res?.data;
    if (
      !data ||
      Array.isArray(data) ||
      (data.ref !== undefined && data.ref !== `refs/tags/${rawTag}`) ||
      !data.object ||
      typeof data.object.sha !== "string" ||
      typeof data.object.type !== "string"
    ) {
      throw new Error(
        Array.isArray(data)
          ? `prefix-matched ${data.length} other ref(s)`
          : `unexpected ref response (${data?.ref ?? "missing object"})`,
      );
    }
    refObj = data.object;
  } catch (e) {
    throw new Error(`Tag "${rawTag}" does not exist on ${owner}/${repo}: ${e.message}`);
  }

  let commitSha = refObj.sha;
  let objType = refObj.type;
  let depth = 0;
  while (objType === "tag") {
    if (++depth > 5) throw new Error(`Tag "${rawTag}" exceeded annotated tag peel depth`);
    const tagRes = await github.rest.git.getTag({ owner, repo, tag_sha: commitSha });
    commitSha = tagRes.data.object.sha;
    objType = tagRes.data.object.type;
  }
  if (objType !== "commit" || !/^[0-9a-f]{40}$/i.test(commitSha)) {
    throw new Error(`Tag "${rawTag}" resolved to non-commit object (${objType}: ${commitSha})`);
  }
  if (expectedCommitSha && commitSha.toLowerCase() !== expectedCommitSha.toLowerCase()) {
    throw new Error(
      `Tag "${rawTag}" moved: expected commit ${expectedCommitSha}, currently points to ${commitSha}`,
    );
  }

  return {
    tag: rawTag,
    version: parsed.version,
    commitSha,
    isPrerelease: parsed.isPrerelease,
  };
}

/**
 * Verify that `package.json`, `src-tauri/Cargo.toml`, and `src-tauri/tauri.conf.json`
 * at the checked-out commit all match the requested release tag (Finding #4).
 */
export function verifyCheckoutVersions({ tag, packageJson, cargoTomlText, tauriConfJson }) {
  const expected = normalizeVersion(tag);
  const errors = [];

  const pkgVer = normalizeVersion(packageJson?.version);
  if (pkgVer !== expected) {
    errors.push(`package.json version "${packageJson?.version}" !== tag "${tag}"`);
  }

  const tauriVer = normalizeVersion(tauriConfJson?.version);
  if (tauriVer !== expected) {
    errors.push(`src-tauri/tauri.conf.json version "${tauriConfJson?.version}" !== tag "${tag}"`);
  }

  const pkgSection = String(cargoTomlText ?? "").match(/\[package\][\s\S]*?(?=\n\[|$)/)?.[0] ?? "";
  const cargoMatch = pkgSection.match(/^\s*version\s*=\s*"([^"]+)"/m);
  const cargoVer = normalizeVersion(cargoMatch?.[1]);
  if (cargoVer !== expected) {
    errors.push(`src-tauri/Cargo.toml version "${cargoMatch?.[1] ?? "missing"}" !== tag "${tag}"`);
  }

  if (errors.length > 0) {
    throw new Error(`Checkout version mismatch for ${tag}:\n- ${errors.join("\n- ")}`);
  }
  return { ok: true, version: expected };
}

/** Paginate all releases (including drafts) via authenticated listReleases. */
export async function listAllReleases({ github, owner, repo }) {
  const all = [];
  for (let page = 1; ; page++) {
    const res = await github.rest.repos.listReleases({
      owner,
      repo,
      per_page: 100,
      page,
    });
    all.push(...res.data);
    if (res.data.length < 100) break;
  }
  return all;
}

/**
 * Paginate listReleases, refuse if any matching release is already published,
 * delete every superseded draft matching `tag`, and create a fresh draft bound
 * to `target_commitish: commitSha` and `prerelease: isPrerelease` (Findings #4, #5, #15).
 */
export async function dedupeAndCreateDraftRelease({
  github,
  owner,
  repo,
  tag,
  commitSha,
  isPrerelease,
}) {
  const releases = await listAllReleases({ github, owner, repo });
  const matches = releases.filter((r) => r.tag_name === tag);

  const published = matches.find((r) => !r.draft);
  if (published) {
    throw new Error(
      `Release ${tag} already exists and is published (id ${published.id}). Refusing to mutate a published release — bump the version instead.`,
    );
  }

  const deletedDraftIds = [];
  for (const draft of matches) {
    // Fresh-check each draft immediately before deletion.
    const fresh = await github.rest.repos.getRelease({
      owner,
      repo,
      release_id: draft.id,
    });
    if (!fresh.data.draft) {
      throw new Error(
        `Release ${tag} (id ${draft.id}) became published before cleanup; refusing to delete.`,
      );
    }
    await github.rest.repos.deleteRelease({
      owner,
      repo,
      release_id: draft.id,
    });
    deletedDraftIds.push(draft.id);
  }

  const { data } = await github.rest.repos.createRelease({
    owner,
    repo,
    tag_name: tag,
    target_commitish: commitSha,
    name: `TailDrop ${tag}`,
    draft: true,
    prerelease: Boolean(isPrerelease),
  });

  return { releaseId: data.id, deletedDraftIds };
}

/** Paginate all assets of one release. */
export async function listAllReleaseAssets({ github, owner, repo, releaseId }) {
  const assets = [];
  for (let page = 1; ; page++) {
    const res = await github.rest.repos.listReleaseAssets({
      owner,
      repo,
      release_id: releaseId,
      per_page: 100,
      page,
    });
    assets.push(...res.data);
    if (res.data.length < 100) break;
  }
  return assets;
}

/**
 * Serialized release upload + single-shot tag-pinned `latest.json` generation
 * + cryptographic minisign validation (Findings #6, #17, #18, #19, #20, #21, #22).
 *
 * Refuses immediately if the target release is no longer a draft (`draft !== true`)
 * or does not match `tag`, so rerunning jobs can NEVER mutate a published release.
 */
export async function uploadAssetsAndBuildManifest({
  github,
  owner,
  repo,
  releaseId,
  tag,
  localFiles,
  tauriConfJson,
  notes = "",
  pubDate = new Date().toISOString(),
  readFile = (p) => readFileSync(p),
}) {
  const rel = await github.rest.repos.getRelease({
    owner,
    repo,
    release_id: releaseId,
  });
  if (!rel.data.draft) {
    throw new Error(
      `Release ${releaseId} (${rel.data.tag_name}) is already published (draft:false); refusing asset mutation.`,
    );
  }
  if (rel.data.tag_name !== tag) {
    throw new Error(`Release ${releaseId} tag "${rel.data.tag_name}" !== expected "${tag}"`);
  }

  // Clear any stale assets left on this draft from a prior failed/retried attempt.
  const existingAssets = await listAllReleaseAssets({ github, owner, repo, releaseId });
  for (const oldAsset of existingAssets) {
    await github.rest.repos.deleteReleaseAsset({
      owner,
      repo,
      asset_id: oldAsset.id,
    });
  }

  const uploadedAssets = [];
  const sigContentsByName = {};
  const artifactBytesByName = {};
  const seenNames = new Set();

  for (const filePath of localFiles) {
    const name = basename(filePath);
    if (name === "latest.json") continue; // generated once below
    if (seenNames.has(name)) {
      throw new Error(`Duplicate build artifact filename "${name}"`);
    }
    seenNames.add(name);

    const bytes = readFile(filePath);
    if (name.endsWith(".sig")) {
      sigContentsByName[name] = Buffer.from(bytes).toString("utf8");
    } else {
      artifactBytesByName[name] = Buffer.from(bytes);
    }

    const uploaded = await github.rest.repos.uploadReleaseAsset({
      owner,
      repo,
      release_id: releaseId,
      name,
      data: bytes,
      headers: {
        "content-type": name.endsWith(".sig")
          ? "text/plain; charset=utf-8"
          : "application/octet-stream",
        "content-length": bytes.length,
      },
    });
    if (uploaded.data.name !== name) {
      throw new Error(
        `GitHub normalized uploaded asset name "${name}" to "${uploaded.data.name}"; refusing mismatched asset filename`,
      );
    }
    uploadedAssets.push({
      id: uploaded.data.id,
      name: uploaded.data.name,
      // Draft API responses use temporary untagged-* URLs. These stop working
      // on publication, so bind the updater URL to the known release tag.
      browser_download_url: `https://github.com/${owner}/${repo}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(uploaded.data.name)}`,
    });
  }

  const manifest = generateUpdaterManifest({
    version: tag,
    tag,
    uploadedAssets,
    sigContentsByName,
    pubDate,
    notes: notes || `TailDrop ${tag}`,
  });

  const pubkeyBase64 = tauriConfJson?.plugins?.updater?.pubkey;
  const validation = validateUpdaterManifest({
    manifest,
    expectedVersion: tag,
    expectedRepo: `${owner}/${repo}`,
    expectedTag: tag,
    releaseAssets: uploadedAssets,
    sidecarSignatures: sigContentsByName,
    artifactBytesByName,
    pubkeyBase64,
    requireCryptographicVerification: true,
  });

  if (!validation.ok) {
    throw new Error(
      `Updater manifest cryptographic validation failed for ${tag}:\n- ${validation.errors.join("\n- ")}`,
    );
  }

  const manifestBytes = Buffer.from(JSON.stringify(manifest, null, 2) + "\n", "utf8");
  const manifestUpload = await github.rest.repos.uploadReleaseAsset({
    owner,
    repo,
    release_id: releaseId,
    name: "latest.json",
    data: manifestBytes,
    headers: {
      "content-type": "application/json",
      "content-length": manifestBytes.length,
    },
  });
  if (manifestUpload.data.name !== "latest.json") {
    throw new Error(
      `GitHub normalized uploaded manifest name "latest.json" to "${manifestUpload.data.name}"`,
    );
  }

  return {
    manifest,
    uploadedAssets: [
      ...uploadedAssets,
      {
        id: manifestUpload.data.id,
        name: manifestUpload.data.name,
        browser_download_url: manifestUpload.data.browser_download_url,
      },
    ],
  };
}

/**
 * Re-verify tag->SHA binding and draft state, compute SemVer `make_latest`
 * promotion against current published stable releases, and publish the release
 * (Findings #4, #5, #19, #23).
 */
export async function publishVerifiedRelease({
  github,
  owner,
  repo,
  releaseId,
  tag,
  expectedCommitSha,
}) {
  const resolved = await resolveReleaseTag({
    github,
    owner,
    repo,
    eventName: "workflow_dispatch",
    dispatchVersion: tag,
    expectedCommitSha,
  });

  const rel = await github.rest.repos.getRelease({
    owner,
    repo,
    release_id: releaseId,
  });
  if (!rel.data.draft) {
    throw new Error(`Release ${releaseId} (${rel.data.tag_name}) is already published; aborting.`);
  }
  if (rel.data.tag_name !== tag) {
    throw new Error(`Release ${releaseId} tag "${rel.data.tag_name}" !== expected "${tag}"`);
  }

  const allReleases = await listAllReleases({ github, owner, repo });
  const existingStableTags = allReleases
    .filter((r) => !r.draft && !r.prerelease && r.id !== releaseId)
    .map((r) => r.tag_name);

  const promote = shouldMarkLatest({
    candidateTag: tag,
    existingStableTags,
  });

  const { data } = await github.rest.repos.updateRelease({
    owner,
    repo,
    release_id: releaseId,
    draft: false,
    prerelease: resolved.isPrerelease,
    make_latest: promote ? "true" : "false",
  });

  return {
    releaseId: data.id,
    tag,
    prerelease: resolved.isPrerelease,
    makeLatest: promote,
    htmlUrl: data.html_url,
  };
}
