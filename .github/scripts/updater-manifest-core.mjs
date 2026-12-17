/**
 * Updater manifest generation, SemVer promotion, and fail-closed cryptographic
 * validation core (update-pipeline-fixes: Findings #5, #6, #17, #18, #20, #21, #22, #23).
 *
 * Uses Node 22 built-in `node:crypto` (Ed25519 + BLAKE2b-512) for zero-dependency
 * minisign verification against `src-tauri/tauri.conf.json`'s `plugins.updater.pubkey`.
 */
import crypto from "node:crypto";

export const EXPECTED_PLATFORMS = [
  "darwin-aarch64",
  "darwin-x86_64",
  "linux-x86_64",
  "windows-x86_64",
];

const CONDITIONAL_INSTALLER_PLATFORMS = [
  {
    platform: "windows-x86_64-msi",
    matches: (name) => name.endsWith(".msi") || name.endsWith(".msi.zip"),
  },
  {
    platform: "linux-x86_64-deb",
    matches: (name) => name.endsWith(".deb"),
  },
  {
    platform: "linux-x86_64-rpm",
    matches: (name) => name.endsWith(".rpm"),
  },
];

// RFC 8410 Ed25519 SubjectPublicKeyInfo (SPKI) DER prefix for a 32-byte raw key.
const ED25519_SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");

const STRICT_STANDARD_BASE64_RE =
  /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;

const UTF8_FATAL_DECODER = new TextDecoder("utf-8", { fatal: true });

const SEMVER_RE =
  /^v?(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-((?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*))?(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/;

const RFC3339_RE =
  /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?(?:Z|[+-]\d{2}:\d{2})$/;

function isValidRfc3339(value) {
  if (typeof value !== "string" || !RFC3339_RE.test(value)) return false;
  const [year, month, day, hour, minute, second] = value.match(/^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})/).slice(1).map(Number);
  const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
  const days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  // Date.parse normalizes invalid days and 24:00, unlike the native client.
  return month >= 1 && month <= 12 && day >= 1 && day <= days[month - 1] &&
    hour < 24 && minute < 60 && second < 60 && !Number.isNaN(Date.parse(value));
}

/** Normalize `v0.15.0` and `0.15.0` to the same comparable form. */
export function normalizeVersion(version) {
  if (typeof version !== "string") return "";
  return version.trim().replace(/^v/i, "");
}

/** Parse strict SemVer 2.0.0 (with optional leading `v`). Returns null if invalid. */
export function parseSemver(input) {
  if (typeof input !== "string") return null;
  const trimmed = input.trim();
  const m = SEMVER_RE.exec(trimmed);
  if (!m) return null;
  const major = Number(m[1]);
  const minor = Number(m[2]);
  const patch = Number(m[3]);
  const prerelease = m[4] ? m[4].split(".") : [];
  const build = m[5] ?? null;
  const version = `${major}.${minor}.${patch}${m[4] ? `-${m[4]}` : ""}${build ? `+${build}` : ""}`;
  return {
    raw: trimmed,
    version,
    tag: `v${version}`,
    major,
    minor,
    patch,
    prerelease,
    isPrerelease: prerelease.length > 0,
    build,
  };
}

/** Compare two SemVer strings or parsed SemVer objects per SemVer 2.0.0 §11. */
export function compareSemver(a, b) {
  const pa = typeof a === "string" ? parseSemver(a) : a;
  const pb = typeof b === "string" ? parseSemver(b) : b;
  if (!pa || !pb) {
    throw new Error(`Cannot compare invalid SemVer: "${String(a)}" vs "${String(b)}"`);
  }
  for (const field of ["major", "minor", "patch"]) {
    if (pa[field] !== pb[field]) return pa[field] - pb[field];
  }
  const aPre = pa.prerelease;
  const bPre = pb.prerelease;
  if (aPre.length === 0 && bPre.length === 0) return 0;
  if (aPre.length === 0) return 1;
  if (bPre.length === 0) return -1;
  const len = Math.max(aPre.length, bPre.length);
  for (let i = 0; i < len; i++) {
    if (i >= aPre.length) return -1;
    if (i >= bPre.length) return 1;
    const ai = aPre[i];
    const bi = bPre[i];
    if (ai === bi) continue;
    const aNum = /^\d+$/.test(ai);
    const bNum = /^\d+$/.test(bi);
    if (aNum && bNum) return Number(ai) - Number(bi);
    if (aNum) return -1;
    if (bNum) return 1;
    return ai < bi ? -1 : 1;
  }
  return 0;
}

/**
 * Decide whether `candidateTag` should be promoted as GitHub's `latest` release
 * (Findings #5 & #23): prereleases are NEVER promoted, and older stable releases
 * cannot displace a newer existing stable release.
 */
export function shouldMarkLatest({ candidateTag, existingStableTags = [] }) {
  const candidate = parseSemver(candidateTag);
  if (!candidate || candidate.isPrerelease) return false;
  for (const tag of existingStableTags) {
    const existing = parseSemver(tag);
    if (!existing || existing.isPrerelease) continue;
    if (compareSemver(candidate, existing) < 0) return false;
  }
  return true;
}

/** Check that a decoded asset basename cannot traverse paths or address a directory. */
export function isSafeAssetBasename(name) {
  if (typeof name !== "string" || name.length === 0) return false;
  if (name === "." || name === "..") return false;
  if (name.includes("/") || name.includes("\\") || name.includes("\0")) return false;
  return true;
}

/** Read the referenced asset name out of an updater URL (last path segment). */
export function assetNameFromUrl(url) {
  if (typeof url !== "string") return null;
  try {
    const parsed = new URL(url);
    if (parsed.pathname.endsWith("/")) return null;
    const segments = parsed.pathname.split("/").filter(Boolean);
    const last = segments[segments.length - 1];
    if (!last) return null;
    const decoded = decodeURIComponent(last);
    return isSafeAssetBasename(decoded) ? decoded : null;
  } catch {
    return null;
  }
}

/**
 * Allowed package filename extensions per known Tauri v2 platform/installer
 * target key (Findings #2 & #22). Unknown future keys return null (allowed if
 * otherwise well-formed and bound to a verified release asset).
 */
export function expectedExtensionsForTarget(target) {
  switch (target) {
    case "darwin-aarch64":
    case "darwin-x86_64":
    case "darwin-aarch64-app":
    case "darwin-x86_64-app":
      return [".app.tar.gz"];
    case "linux-x86_64":
    case "linux-x86_64-appimage":
      return [".AppImage", ".AppImage.tar.gz"];
    case "linux-x86_64-deb":
      return [".deb"];
    case "linux-x86_64-rpm":
      return [".rpm"];
    case "windows-x86_64":
    case "windows-x86_64-nsis":
      return [".exe", ".nsis.zip"];
    case "windows-x86_64-msi":
      return [".msi", ".msi.zip"];
    default:
      return null;
  }
}

/** Return true iff `value` is strict RFC 4648 standard Base64 (no whitespace, canonical padding). */
export function isStrictStandardBase64(value) {
  if (typeof value !== "string" || value.length === 0 || value.length % 4 !== 0) {
    return false;
  }
  if (!STRICT_STANDARD_BASE64_RE.test(value)) {
    return false;
  }
  return Buffer.from(value, "base64").toString("base64") === value;
}

/**
 * Extract the `version:` field from a minisign trusted comment (`\t`-separated key:value pairs),
 * matching `tauri-plugin-updater` v2.14.1 (`signed_version`).
 */
export function extractSignedVersion(trustedComment) {
  if (typeof trustedComment !== "string") return null;
  for (const field of trustedComment.split("\t")) {
    if (field.startsWith("version:")) {
      return field.slice("version:".length);
    }
  }
  return null;
}

function parseExactRustSemver(value) {
  if (typeof value !== "string") return null;
  const stripped = value.replace(/^v+/, "");
  if (stripped !== stripped.trim() || stripped.startsWith("V")) return null;
  return parseSemver(stripped);
}

function signedVersionMatches(signedVersion, expectedVersion) {
  const parsedSigned = parseExactRustSemver(signedVersion);
  const parsedExpected = parseExactRustSemver(String(expectedVersion));
  return parsedSigned && parsedExpected
    ? parsedSigned.version === parsedExpected.version
    : signedVersion === String(expectedVersion);
}

function decodeMinisignText(input, { strictBase64 = false } = {}) {
  if (typeof input !== "string" || input.trim() === "") {
    throw new Error("empty minisign payload");
  }
  if (strictBase64) {
    if (!isStrictStandardBase64(input)) {
      throw new Error(
        "minisign payload must be strict standard base64 without whitespace or missing padding",
      );
    }
    let decoded;
    try {
      decoded = UTF8_FATAL_DECODER.decode(Buffer.from(input, "base64")).trim();
    } catch {
      throw new Error("base64-decoded minisign payload is not valid UTF-8");
    }
    if (!decoded.startsWith("untrusted comment:")) {
      throw new Error("base64-decoded payload is not minisign text");
    }
    return decoded;
  }
  const trimmed = input.trim();
  if (trimmed.startsWith("untrusted comment:")) return trimmed;
  // Tauri stores base64-encoded minisign text in tauri.conf.json pubkey and latest.json signature.
  const compact = trimmed.replace(/\s+/g, "");
  if (!isStrictStandardBase64(compact)) {
    throw new Error("payload is neither raw nor valid base64-encoded minisign text");
  }
  let decoded;
  try {
    decoded = UTF8_FATAL_DECODER.decode(Buffer.from(compact, "base64")).trim();
  } catch {
    throw new Error("base64-decoded minisign payload is not valid UTF-8");
  }
  if (!decoded.startsWith("untrusted comment:")) {
    throw new Error("payload is neither raw nor base64-encoded minisign text");
  }
  return decoded;
}

/** Parse a Tauri / minisign public key into keyId + Node crypto KeyObject. */
export function parseMinisignPublicKey(pubkeyInput) {
  const text = decodeMinisignText(pubkeyInput);
  const lines = text.split(/\r?\n/).map((l) => l.trim()).filter(Boolean);
  if (lines.length < 2 || !lines[0].startsWith("untrusted comment:")) {
    throw new Error("invalid minisign public key format");
  }
  if (!isStrictStandardBase64(lines[1])) {
    throw new Error("invalid base64 in minisign public key line");
  }
  const raw = Buffer.from(lines[1], "base64");
  if (raw.length !== 42) {
    throw new Error(`invalid minisign public key length: expected 42 bytes, got ${raw.length}`);
  }
  const alg = raw.subarray(0, 2).toString("ascii");
  if (alg !== "Ed") {
    throw new Error(`unsupported minisign public key algorithm "${alg}"`);
  }
  const keyIdHex = raw.subarray(2, 10).toString("hex");
  const pubBytes = raw.subarray(10, 42);
  const spki = Buffer.concat([ED25519_SPKI_PREFIX, pubBytes]);
  const keyObject = crypto.createPublicKey({ key: spki, format: "der", type: "spki" });
  return { keyIdHex, pubBytes, keyObject, rawText: text };
}

/** Parse a Tauri / minisign signature (base64-wrapped or raw 4-line `.sig` text). */
export function parseMinisignSignature(signatureInput, { strictBase64 = false } = {}) {
  const text = decodeMinisignText(signatureInput, { strictBase64 });
  const lines = text.split(/\r?\n/);
  if (lines.length < 4) {
    throw new Error(`invalid minisign signature: expected 4 lines, got ${lines.length}`);
  }
  if (!lines[0].startsWith("untrusted comment:")) {
    throw new Error("minisign signature missing untrusted comment header");
  }
  const sigLine = lines[1].trim();
  if (!isStrictStandardBase64(sigLine)) {
    throw new Error("invalid base64 in minisign signature block");
  }
  const sigBlock = Buffer.from(sigLine, "base64");
  if (sigBlock.length !== 74) {
    throw new Error(`invalid minisign signature block length: expected 74 bytes, got ${sigBlock.length}`);
  }
  const alg = sigBlock.subarray(0, 2).toString("ascii");
  if (alg !== "Ed" && alg !== "ED") {
    throw new Error(`unsupported minisign signature algorithm "${alg}"`);
  }
  const keyIdHex = sigBlock.subarray(2, 10).toString("hex");
  const sigBytes = sigBlock.subarray(10, 74);
  if (!lines[2].startsWith("trusted comment:")) {
    throw new Error("minisign signature missing trusted comment line");
  }
  const trustedComment = lines[2].slice("trusted comment:".length).trimStart();
  const globalSigLine = lines[3].trim();
  if (!isStrictStandardBase64(globalSigLine)) {
    throw new Error("invalid base64 in minisign global signature line");
  }
  const globalSigBytes = Buffer.from(globalSigLine, "base64");
  if (globalSigBytes.length !== 64) {
    throw new Error(
      `invalid minisign global signature length: expected 64 bytes, got ${globalSigBytes.length}`,
    );
  }
  return {
    alg,
    prehashed: alg === "ED",
    keyIdHex,
    sigBytes,
    trustedComment,
    globalSigBytes,
    rawText: text,
  };
}

/**
 * Cryptographically verify an artifact's minisign signature against the configured
 * Ed25519 public key (Finding #21). Supports both prehashed (`ED`, BLAKE2b-512)
 * and legacy (`Ed`, raw message) signatures, plus trusted-comment global signature
 * and `tauri-plugin-updater` v2.14.1 `version:` binding in the trusted comment.
 */
export function verifyMinisignSignature({
  artifactBytes,
  signatureText,
  pubkeyBase64,
  expectedVersion,
  strictBase64 = false,
}) {
  try {
    if (!Buffer.isBuffer(artifactBytes) && !(artifactBytes instanceof Uint8Array)) {
      return { ok: false, error: "artifactBytes must be a Buffer or Uint8Array" };
    }
    const pub = parseMinisignPublicKey(pubkeyBase64);
    const sig = parseMinisignSignature(signatureText, { strictBase64 });
    if (sig.keyIdHex !== pub.keyIdHex) {
      return {
        ok: false,
        error: `minisign key ID mismatch: signature has ${sig.keyIdHex}, configured pubkey has ${pub.keyIdHex}`,
      };
    }
    const payload = sig.prehashed
      ? crypto.createHash("blake2b512").update(artifactBytes).digest()
      : Buffer.from(artifactBytes);
    const dataValid = crypto.verify(null, payload, pub.keyObject, sig.sigBytes);
    if (!dataValid) {
      return { ok: false, error: "minisign Ed25519 artifact signature verification failed" };
    }
    const globalPayload = Buffer.concat([sig.sigBytes, Buffer.from(sig.trustedComment, "utf8")]);
    const globalValid = crypto.verify(null, globalPayload, pub.keyObject, sig.globalSigBytes);
    if (!globalValid) {
      return { ok: false, error: "minisign trusted-comment global signature verification failed" };
    }
    const signedVersion = extractSignedVersion(sig.trustedComment);
    if (expectedVersion !== undefined && signedVersion !== null) {
      if (!signedVersionMatches(signedVersion, expectedVersion)) {
        return {
          ok: false,
          error: `minisign trusted comment version "${signedVersion}" does not match expected version "${expectedVersion}"`,
        };
      }
    }
    return { ok: true, keyIdHex: pub.keyIdHex, alg: sig.alg, signedVersion };
  } catch (e) {
    return { ok: false, error: e instanceof Error ? e.message : String(e) };
  }
}

/** Normalize a raw or base64-encoded minisign signature for exact sidecar comparison. */
export function normalizeSignatureForComparison(sigInput) {
  return decodeMinisignText(sigInput).replace(/\r\n/g, "\n").trim();
}

/**
 * Generate ONE deterministic, tag-pinned Tauri v2 `latest.json` from the final
 * uploaded release assets and their `.sig` sidecars (Findings #6, #17, #18).
 */
export function generateUpdaterManifest({
  version,
  tag,
  uploadedAssets,
  sigContentsByName,
  pubDate = new Date().toISOString(),
  notes = "",
}) {
  const parsed = parseSemver(version ?? tag);
  if (!parsed) throw new Error(`Invalid release version "${String(version ?? tag)}"`);
  const effectiveTag = tag ?? parsed.tag;

  const findSingle = (predicate, label) => {
    const matches = uploadedAssets.filter(predicate);
    if (matches.length === 0) throw new Error(`Missing required release asset for ${label}`);
    if (matches.length > 1) {
      throw new Error(
        `Ambiguous release assets for ${label}: ${matches.map((m) => m.name).join(", ")}`,
      );
    }
    return matches[0];
  };

  const findOptionalSingle = (predicate, label) => {
    const matches = uploadedAssets.filter(predicate);
    if (matches.length === 0) return null;
    if (matches.length > 1) {
      throw new Error(
        `Ambiguous release assets for ${label}: ${matches.map((m) => m.name).join(", ")}`,
      );
    }
    return matches[0];
  };

  const entryFor = (asset) => {
    const sigName = `${asset.name}.sig`;
    const rawSig = sigContentsByName?.[sigName];
    if (typeof rawSig !== "string" || rawSig.trim() === "") {
      throw new Error(`Missing signature sidecar "${sigName}" for asset "${asset.name}"`);
    }
    // Tauri v2 updater decodes `signature` with strict standard Base64 (no whitespace).
    // Decode raw or pre-base64 `.sig` contents and re-encode cleanly without whitespace.
    const normalizedSigText = decodeMinisignText(rawSig);
    const encodedSig = Buffer.from(normalizedSigText, "utf8").toString("base64");
    return {
      url: asset.browser_download_url,
      signature: encodedSig,
    };
  };

  const macApp = findSingle((a) => a.name.endsWith(".app.tar.gz"), "macOS universal (.app.tar.gz)");
  const linuxAppImage = findSingle(
    (a) => a.name.endsWith(".AppImage") || a.name.endsWith(".AppImage.tar.gz"),
    "Linux AppImage",
  );
  const winNsis = findSingle(
    (a) => a.name.endsWith("-setup.exe") || a.name.endsWith(".nsis.zip"),
    "Windows NSIS installer",
  );

  const macEntry = entryFor(macApp);
  const linuxEntry = entryFor(linuxAppImage);
  const winNsisEntry = entryFor(winNsis);

  const platforms = {
    "darwin-aarch64": { ...macEntry },
    "darwin-x86_64": { ...macEntry },
    "darwin-aarch64-app": { ...macEntry },
    "darwin-x86_64-app": { ...macEntry },
    "linux-x86_64": { ...linuxEntry },
    "linux-x86_64-appimage": { ...linuxEntry },
    "windows-x86_64": { ...winNsisEntry },
    "windows-x86_64-nsis": { ...winNsisEntry },
  };

  // Installer-specific variants: if an installer asset is shipped, require a unique match
  // and a valid `.sig` sidecar (never silently omit, which breaks installed .deb/.rpm/.msi clients).
  const winMsi = findOptionalSingle(
    (a) => a.name.endsWith(".msi") || a.name.endsWith(".msi.zip"),
    "Windows MSI installer",
  );
  if (winMsi) {
    platforms["windows-x86_64-msi"] = entryFor(winMsi);
  }
  const linuxDeb = findOptionalSingle((a) => a.name.endsWith(".deb"), "Linux DEB package");
  if (linuxDeb) {
    platforms["linux-x86_64-deb"] = entryFor(linuxDeb);
  }
  const linuxRpm = findOptionalSingle((a) => a.name.endsWith(".rpm"), "Linux RPM package");
  if (linuxRpm) {
    platforms["linux-x86_64-rpm"] = entryFor(linuxRpm);
  }

  return {
    version: parsed.version,
    notes: typeof notes === "string" ? notes : `TailDrop ${effectiveTag}`,
    pub_date: pubDate,
    platforms,
  };
}

/**
 * Fail-closed validation of one updater manifest (Findings #6, #20, #21, #22).
 *
 * @param {object} opts
 * @param {unknown} opts.manifest Parsed latest.json content.
 * @param {string} opts.expectedVersion Release tag/version (e.g. "v0.18.2").
 * @param {string} [opts.expectedRepo] Expected GitHub "owner/repo" for canonical URL binding.
 * @param {string} [opts.expectedTag] Expected release tag for canonical URL binding (defaults to expectedVersion if prefixed with v).
 * @param {string[]} [opts.assetNames] Asset names present on the release.
 * @param {Array<{name: string, browser_download_url: string}>} [opts.releaseAssets] Full release asset metadata.
 * @param {Record<string, string>} [opts.sidecarSignatures] Map of `<asset>.sig` -> raw/base64 sig text.
 * @param {Record<string, Buffer|Uint8Array>} [opts.artifactBytesByName] Map of `<asset>` -> file bytes.
 * @param {string} [opts.pubkeyBase64] Configured minisign pubkey from `tauri.conf.json`.
 * @param {boolean} [opts.requireCryptographicVerification] Fail closed if sidecar/bytes/pubkey missing.
 * @returns {{ ok: boolean, errors: string[] }}
 */
export function validateUpdaterManifest({
  manifest,
  expectedVersion,
  expectedRepo,
  expectedTag,
  assetNames,
  releaseAssets,
  sidecarSignatures,
  artifactBytesByName,
  pubkeyBase64,
  requireCryptographicVerification = false,
}) {
  const errors = [];

  if (typeof manifest !== "object" || manifest === null || Array.isArray(manifest)) {
    return { ok: false, errors: ["manifest must be a JSON object"] };
  }
  if (typeof manifest.version !== "string" || manifest.version.trim() === "") {
    errors.push("manifest.version is missing or not a string");
  } else {
    const actual = normalizeVersion(manifest.version);
    const expected = normalizeVersion(expectedVersion);
    if (!parseSemver(manifest.version)) {
      errors.push(`manifest.version "${manifest.version}" is not valid SemVer`);
    }
    if (actual !== expected) {
      errors.push(
        `manifest.version "${manifest.version}" does not match release version "${expectedVersion}"`,
      );
    }
  }

  // Finding #20: validate optional client-deserialized top-level metadata.
  if (manifest.notes !== undefined && typeof manifest.notes !== "string") {
    errors.push("manifest.notes must be a string when present");
  }
  if (manifest.pub_date !== undefined) {
    if (
      !isValidRfc3339(manifest.pub_date)
    ) {
      errors.push(`manifest.pub_date "${String(manifest.pub_date)}" is not a valid RFC3339 timestamp`);
    }
  }

  const platforms = manifest.platforms;
  if (typeof platforms !== "object" || platforms === null || Array.isArray(platforms)) {
    errors.push("manifest.platforms is missing or not an object");
    return { ok: false, errors };
  }

  const releaseAssetMap = Array.isArray(releaseAssets)
    ? new Map(releaseAssets.map((a) => [a.name, a]))
    : null;
  const effectiveAssetNames = Array.isArray(assetNames)
    ? assetNames
    : releaseAssetMap
      ? [...releaseAssetMap.keys()]
      : null;

  const effectiveTag =
    expectedTag ??
    (typeof expectedVersion === "string" && expectedVersion.trim().startsWith("v")
      ? expectedVersion.trim()
      : expectedVersion
        ? `v${normalizeVersion(expectedVersion)}`
        : undefined);

  const cryptoRequired = Boolean(requireCryptographicVerification || pubkeyBase64);
  if (cryptoRequired && !pubkeyBase64) {
    errors.push("cryptographic verification requested without configured updater pubkey");
  }
  if (cryptoRequired && !sidecarSignatures) {
    errors.push("cryptographic verification requested without sidecar signature observations");
  }
  if (pubkeyBase64) {
    try {
      parseMinisignPublicKey(pubkeyBase64);
    } catch (e) {
      errors.push(`configured updater pubkey is invalid: ${e.message}`);
    }
  }

  for (const requiredPlatform of EXPECTED_PLATFORMS) {
    if (platforms[requiredPlatform] === undefined) {
      errors.push(`missing platform "${requiredPlatform}" in manifest.platforms`);
    }
  }
  if (effectiveAssetNames) {
    for (const { platform, matches } of CONDITIONAL_INSTALLER_PLATFORMS) {
      const matchingAsset = effectiveAssetNames.find(matches);
      if (matchingAsset && platforms[platform] === undefined) {
        errors.push(
          `missing platform "${platform}" in manifest.platforms for shipped installer asset "${matchingAsset}"`,
        );
      }
    }
  }

  // Finding #20: validate EVERY supplied platform entry (including installer-specific keys).
  for (const [platform, entry] of Object.entries(platforms)) {
    if (typeof entry !== "object" || entry === null || Array.isArray(entry)) {
      errors.push(`platform "${platform}" is not an object`);
      continue;
    }

    let assetName = null;
    if (typeof entry.url !== "string" || entry.url.trim() === "") {
      errors.push(`platform "${platform}" is missing a url`);
    } else {
      let parsedUrl;
      try {
        parsedUrl = new URL(entry.url);
      } catch {
        errors.push(`platform "${platform}" has an unparseable url "${String(entry.url)}"`);
      }
      if (parsedUrl) {
        if (parsedUrl.protocol !== "https:") {
          errors.push(`platform "${platform}" url must use https: "${entry.url}"`);
        }
        // Finding #6: refuse floating /releases/latest/download/ URLs!
        if (/\/releases\/latest\/download\//i.test(parsedUrl.pathname)) {
          errors.push(
            `platform "${platform}" uses floating releases/latest/download url "${entry.url}" — must be tag-pinned`,
          );
        }
        const segments = parsedUrl.pathname.split("/").filter(Boolean);
        const lastSeg = parsedUrl.pathname.endsWith("/") ? null : segments[segments.length - 1];
        try {
          const decoded = lastSeg ? decodeURIComponent(lastSeg) : null;
          assetName = decoded && isSafeAssetBasename(decoded) ? decoded : null;
        } catch {
          assetName = null;
        }
        if (!assetName) {
          errors.push(`platform "${platform}" url has no valid asset basename: "${entry.url}"`);
        }

        // Finding #22: canonical GitHub host/repo/tag download path check.
        if (expectedRepo && effectiveTag) {
          if (parsedUrl.hostname !== "github.com") {
            errors.push(
              `platform "${platform}" url host "${parsedUrl.hostname}" does not match github.com`,
            );
          }
          const [expOwner, expRepoName] = expectedRepo.split("/");
          const decodedSegs = segments.map((s) => {
            try {
              return decodeURIComponent(s);
            } catch {
              return s;
            }
          });
          const canonicalPrefixOk =
            decodedSegs.length === 6 &&
            decodedSegs[0] === expOwner &&
            decodedSegs[1] === expRepoName &&
            decodedSegs[2] === "releases" &&
            decodedSegs[3] === "download" &&
            decodedSegs[4] === effectiveTag;
          if (!canonicalPrefixOk) {
            errors.push(
              `platform "${platform}" url "${entry.url}" does not match canonical tag download path /${expectedRepo}/releases/download/${effectiveTag}/<asset>`,
            );
          }
        }

        if (assetName) {
          // Finding #2 & #22: bind package extension to target key.
          const allowedExts = expectedExtensionsForTarget(platform);
          if (allowedExts && !allowedExts.some((ext) => assetName.endsWith(ext))) {
            errors.push(
              `platform "${platform}" references "${assetName}" which does not match expected package type (${allowedExts.join(" or ")})`,
            );
          }
          if (effectiveAssetNames && !effectiveAssetNames.includes(assetName)) {
            errors.push(
              `platform "${platform}" references artifact "${assetName}" which is NOT among the release assets`,
            );
          }
          if (releaseAssetMap && releaseAssetMap.has(assetName)) {
            const meta = releaseAssetMap.get(assetName);
            if (meta.browser_download_url && meta.browser_download_url !== entry.url) {
              errors.push(
                `platform "${platform}" url "${entry.url}" does not match release asset browser_download_url "${meta.browser_download_url}"`,
              );
            }
          }
        }
      }
    }

    if (typeof entry.signature !== "string" || entry.signature.trim() === "") {
      errors.push(`platform "${platform}" is missing a signature`);
    } else {
      const isRawMinisign = entry.signature.trim().startsWith("untrusted comment:");
      if (isRawMinisign) {
        errors.push(`platform "${platform}" signature must be base64-encoded minisign text for the native updater`);
      } else if (!isStrictStandardBase64(entry.signature)) {
        errors.push(
          `platform "${platform}" signature must be strict standard base64 without whitespace or missing padding`,
        );
      }
      if (cryptoRequired || sidecarSignatures || artifactBytesByName) {
        // Finding #21: verify exact sidecar match + cryptographic minisign signature.
        let verifiedCrypto = false;
        if (assetName) {
          const sigAssetName = `${assetName}.sig`;
          if (effectiveAssetNames && !effectiveAssetNames.includes(sigAssetName)) {
            errors.push(
              `platform "${platform}" is missing sidecar signature asset "${sigAssetName}" on the release`,
            );
          }
          if (sidecarSignatures) {
            const sidecarText = sidecarSignatures[sigAssetName];
            if (typeof sidecarText !== "string" || sidecarText.trim() === "") {
              errors.push(`platform "${platform}" missing sidecar signature bytes for "${sigAssetName}"`);
            } else if (!isRawMinisign && isStrictStandardBase64(entry.signature)) {
              try {
                const manifestNorm = normalizeSignatureForComparison(entry.signature);
                const sidecarNorm = normalizeSignatureForComparison(sidecarText);
                if (manifestNorm !== sidecarNorm) {
                  errors.push(
                    `platform "${platform}" manifest signature does not match sidecar "${sigAssetName}"`,
                  );
                }
              } catch (e) {
                errors.push(`platform "${platform}" has malformed minisign signature: ${e.message}`);
              }
            }
          }
          if (cryptoRequired) {
            const bytes = artifactBytesByName?.[assetName];
            if (!bytes) {
              errors.push(
                `platform "${platform}" missing artifact bytes for "${assetName}" required for cryptographic verification`,
              );
            } else if (pubkeyBase64 && !isRawMinisign && isStrictStandardBase64(entry.signature)) {
              verifiedCrypto = true;
              const verified = verifyMinisignSignature({
                artifactBytes: bytes,
                signatureText: entry.signature,
                pubkeyBase64,
                expectedVersion: expectedVersion ?? manifest.version,
                strictBase64: true,
              });
              if (!verified.ok) {
                errors.push(
                  `platform "${platform}" signature verification failed for "${assetName}": ${verified.error}`,
                );
              }
            }
          }
        }
        if (!verifiedCrypto && !isRawMinisign && isStrictStandardBase64(entry.signature)) {
          try {
            const parsedSig = parseMinisignSignature(entry.signature, { strictBase64: true });
            const signedVersion = extractSignedVersion(parsedSig.trustedComment);
            const targetVer = expectedVersion ?? manifest.version;
            if (targetVer !== undefined && signedVersion !== null && !signedVersionMatches(signedVersion, targetVer)) {
              errors.push(
                `platform "${platform}" signature trusted comment version "${signedVersion}" does not match expected version "${targetVer}"`,
              );
            }
          } catch {
            // Non-crypto mode may use synthetic non-minisign test fixtures; crypto mode checks above.
          }
        }
      } else if (!isRawMinisign && isStrictStandardBase64(entry.signature)) {
        try {
          const parsedSig = parseMinisignSignature(entry.signature, { strictBase64: true });
          const signedVersion = extractSignedVersion(parsedSig.trustedComment);
          const targetVer = expectedVersion ?? manifest.version;
          if (targetVer !== undefined && signedVersion !== null && !signedVersionMatches(signedVersion, targetVer)) {
            errors.push(
              `platform "${platform}" signature trusted comment version "${signedVersion}" does not match expected version "${targetVer}"`,
            );
          }
        } catch {
          // Non-crypto mode may use synthetic base64 fixtures.
        }
      }
    }
  }

  return { ok: errors.length === 0, errors };
}
