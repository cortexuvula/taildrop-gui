#!/usr/bin/env node
/**
 * CLI for validateUpdaterManifest: fail-closed pre-publish check of the
 * Tauri updater `latest.json` against the release's platform matrix, canonical
 * tag-pinned download URLs, `.sig` sidecars, and minisign cryptographic pubkey.
 *
 * Usage:
 *   node validate-updater-manifest.mjs \
 *     --manifest latest.json \
 *     --version v0.18.2 \
 *     [--repo cortexuvula/taildrop-gui] \
 *     [--tag v0.18.2] \
 *     [--assets release-asset-names.json] \
 *     [--assets-meta release-assets-meta.json] \
 *     [--artifacts-dir /path/to/downloaded-assets] \
 *     [--tauri-conf src-tauri/tauri.conf.json] \
 *     [--pubkey <base64>]
 */
import { readFileSync, statSync } from "node:fs";
import { isAbsolute, relative, resolve } from "node:path";
import { assetNameFromUrl, validateUpdaterManifest } from "./updater-manifest-core.mjs";

function usage() {
  process.stderr.write(
    "usage: validate-updater-manifest.mjs --manifest <latest.json> --version <vX.Y.Z> [--repo <owner/repo>] [--tag <vX.Y.Z>] [--assets <names.json>] [--assets-meta <meta.json>] [--artifacts-dir <dir>] [--tauri-conf <tauri.conf.json>] [--pubkey <base64>]\n",
  );
  process.exit(2);
}

function arg(name) {
  const idx = process.argv.indexOf(name);
  return idx >= 0 ? process.argv[idx + 1] : undefined;
}

const manifestPath = arg("--manifest");
const version = arg("--version");
const expectedRepo = arg("--repo");
const expectedTag = arg("--tag");
const assetsPath = arg("--assets");
const assetsMetaPath = arg("--assets-meta");
const artifactsDir = arg("--artifacts-dir");
const tauriConfPath = arg("--tauri-conf");
let pubkeyBase64 = arg("--pubkey");

if (!manifestPath || !version) usage();

let manifest;
try {
  manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
} catch (e) {
  process.stderr.write(`FAIL: cannot read/parse manifest "${manifestPath}": ${e.message}\n`);
  process.exit(1);
}

let assetNames;
if (assetsPath) {
  try {
    const parsed = JSON.parse(readFileSync(assetsPath, "utf8"));
    if (!Array.isArray(parsed)) {
      process.stderr.write(`FAIL: "${assetsPath}" must contain a JSON array of asset names\n`);
      process.exit(1);
    }
    assetNames = parsed.map(String);
  } catch (e) {
    process.stderr.write(`FAIL: cannot read assets list "${assetsPath}": ${e.message}\n`);
    process.exit(1);
  }
}

let releaseAssets;
if (assetsMetaPath) {
  try {
    const parsed = JSON.parse(readFileSync(assetsMetaPath, "utf8"));
    if (!Array.isArray(parsed)) {
      process.stderr.write(`FAIL: "${assetsMetaPath}" must contain a JSON array of asset objects\n`);
      process.exit(1);
    }
    releaseAssets = parsed;
  } catch (e) {
    process.stderr.write(`FAIL: cannot read assets metadata "${assetsMetaPath}": ${e.message}\n`);
    process.exit(1);
  }
}

if (!pubkeyBase64 && tauriConfPath) {
  try {
    const conf = JSON.parse(readFileSync(tauriConfPath, "utf8"));
    pubkeyBase64 = conf?.plugins?.updater?.pubkey;
  } catch (e) {
    process.stderr.write(`FAIL: cannot read tauri config "${tauriConfPath}": ${e.message}\n`);
    process.exit(1);
  }
}

let sidecarSignatures;
let artifactBytesByName;
if (artifactsDir) {
  sidecarSignatures = {};
  artifactBytesByName = {};
  const resolvedArtifactsDir = resolve(artifactsDir);
  const readRegularFile = (fileName, encoding) => {
    const candidate = resolve(resolvedArtifactsDir, fileName);
    const rel = relative(resolvedArtifactsDir, candidate);
    if (!rel || rel.startsWith("..") || isAbsolute(rel)) return undefined;
    let st;
    try {
      st = statSync(candidate);
    } catch {
      return undefined;
    }
    if (!st.isFile()) return undefined;
    return encoding ? readFileSync(candidate, encoding) : readFileSync(candidate);
  };
  const platforms = manifest?.platforms && typeof manifest.platforms === "object"
    ? Object.values(manifest.platforms)
    : [];
  const referenced = new Set();
  for (const entry of platforms) {
    const name = assetNameFromUrl(entry?.url);
    if (name) referenced.add(name);
  }
  for (const name of referenced) {
    const artifactBytes = readRegularFile(name);
    if (artifactBytes !== undefined) {
      artifactBytesByName[name] = artifactBytes;
    }
    const sigName = `${name}.sig`;
    const sigText = readRegularFile(sigName, "utf8");
    if (sigText !== undefined) {
      sidecarSignatures[sigName] = sigText;
    }
  }
}

const requireCryptographicVerification = Boolean(artifactsDir || pubkeyBase64 || tauriConfPath);

const { ok, errors } = validateUpdaterManifest({
  manifest,
  expectedVersion: version,
  expectedRepo,
  expectedTag,
  assetNames,
  releaseAssets,
  sidecarSignatures,
  artifactBytesByName,
  pubkeyBase64,
  requireCryptographicVerification,
});

for (const error of errors) process.stderr.write(`FAIL: ${error}\n`);
if (!ok) {
  process.stderr.write(
    `Updater manifest validation failed for ${version} — publish is blocked.\n`,
  );
  process.exit(1);
}
process.stdout.write(`Updater manifest validation passed for ${version}.\n`);
process.exit(0);
