#!/usr/bin/env node
// Prisma Desktop — десктопный клиент Prisma на Tauri.
// Copyright (C) 2026 Sheinices
// SPDX-License-Identifier: AGPL-3.0-only

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream, promises as fs } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const manifest = JSON.parse(await fs.readFile(path.join(root, "build/media-tools.json"), "utf8"));
const hostTargets = {
  "darwin-arm64": "aarch64-apple-darwin",
  "darwin-x64": "x86_64-apple-darwin",
  "linux-x64": "x86_64-unknown-linux-gnu",
  "win32-x64": "x86_64-pc-windows-msvc",
};
const hostTarget = hostTargets[`${process.platform}-${process.arch}`];
const target = process.argv[2] || process.env.TAURI_ENV_TARGET_TRIPLE || hostTarget;
const assets = manifest.platforms[target] ?? [];
const deploymentTarget = manifest.macos.deploymentTargets[target];
if (!deploymentTarget && !assets.length) {
  throw new Error(`Нет закреплённой сборки FFmpeg для ${target}`);
}

const resources = path.join(root, "src-tauri/resources/media-tools");
const binaries = path.join(root, "src-tauri/binaries");
const extension = target.includes("-windows-") ? ".exe" : "";

function destination(entry) {
  if (entry.resource) {
    return path.join(resources, entry.resource);
  }
  return path.join(binaries, `prisma-${entry.tool}-${target}${extension}`);
}

async function sha256(file) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(file)) {
    hash.update(chunk);
  }
  return hash.digest("hex");
}

async function matches(file, expected) {
  try {
    return (await sha256(file)) === expected;
  } catch (error) {
    if (error.code === "ENOENT") {
      return false;
    }
    throw error;
  }
}

async function download(asset, file) {
  console.log(`Download ${asset.url}`);
  const args = [
    "--fail", "--location", "--silent", "--show-error",
    "--retry", "3", "--connect-timeout", "20",
    "--speed-limit", "1024", "--speed-time", "120",
    "--proto", "=https", "--proto-redir", "=https",
    "--output", file, asset.url,
  ];
  execFileSync("curl", args, { stdio: "inherit" });
  if (!(await matches(file, asset.sha256))) {
    throw new Error(`${asset.url}: SHA-256 не совпадает`);
  }
}

function extract(archive, url, members, directory) {
  // GNU tar on Linux cannot read ZIP. macOS and Windows ship libarchive tar.
  if (process.platform === "linux" && url.endsWith(".zip")) {
    execFileSync("unzip", ["-q", archive, ...members, "-d", directory]);
  } else {
    const tar = process.platform === "win32"
      ? path.join(process.env.SystemRoot, "System32", "tar.exe")
      : "tar";
    execFileSync(tar, ["-xf", archive, "-C", directory, ...members]);
  }
}

await fs.mkdir(resources, { recursive: true });
await fs.mkdir(binaries, { recursive: true });
const staging = await fs.mkdtemp(path.join(binaries, ".prepare-"));
const keep = new Set(["README.md", "manifest.json"]);
const ready = [];

async function prepareMacTools() {
  if (process.platform !== "darwin") {
    throw new Error("Для сборки FFmpeg для macOS нужен macOS SDK");
  }
  const script = path.join(root, "scripts/build-macos-media.sh");
  const { ffmpeg, x264 } = manifest.macos;
  const sdk = execFileSync("xcrun", ["--sdk", "macosx", "--show-sdk-build-version"]).toString();
  const compiler = execFileSync("xcrun", ["clang", "--version"]).toString();
  const recipe = JSON.stringify([
    target, deploymentTarget, sdk, compiler, ffmpeg, x264, await sha256(script),
  ]);
  const key = createHash("sha256").update(recipe).digest("hex");
  const cache = path.join(root, "src-tauri/target/media-tools", target, key);
  const names = ["ffmpeg", "ffprobe", "FFmpeg-LICENSE.txt", "FFmpeg-README.txt", "x264-COPYING.txt"];
  const receipt = path.join(cache, "checksums.json");
  let hashes = {};
  try {
    hashes = JSON.parse(await fs.readFile(receipt, "utf8")) ?? {};
  } catch (error) {
    if (error.code !== "ENOENT" && !(error instanceof SyntaxError)) {
      throw error;
    }
  }
  const cached = await Promise.all(names.map(async (name) => {
    const hash = hashes[name];
    if (typeof hash !== "string" || !/^[a-f0-9]{64}$/.test(hash)) {
      return false;
    }
    return matches(path.join(cache, hash), hash);
  }));

  if (!cached.every(Boolean)) {
    await fs.mkdir(cache, { recursive: true });
    const build = await fs.mkdtemp(path.join(cache, ".build-"));
    try {
      const ffmpegSource = path.join(build, "ffmpeg.source");
      const x264Source = path.join(build, "x264.source");
      await download(ffmpeg, ffmpegSource);
      await download(x264, x264Source);
      const args = [script, target, deploymentTarget, build, ffmpegSource, x264Source];
      execFileSync("bash", args, { stdio: "inherit" });

      hashes = {};
      for (const name of names) {
        const file = path.join(build, name);
        hashes[name] = await sha256(file);
        // Concurrent builds can publish different binaries for the same recipe.
        // Each receipt names immutable files, so either build stays usable.
        await fs.rename(file, path.join(cache, hashes[name]));
      }
      await fs.writeFile(path.join(build, "checksums.json"), JSON.stringify(hashes));
      await fs.rename(path.join(build, "checksums.json"), receipt);
    } finally {
      await fs.rm(build, { recursive: true, force: true });
    }
  }

  for (const name of names) {
    const resource = name.endsWith(".txt");
    if (resource) {
      keep.add(name);
    }
    const output = destination(resource ? { resource: name } : { tool: name });
    if (await matches(output, hashes[name])) {
      continue;
    }
    const file = path.join(staging, name);
    await fs.copyFile(path.join(cache, hashes[name]), file);
    if (!(await matches(file, hashes[name]))) {
      throw new Error(`${name}: SHA-256 не совпадает`);
    }
    ready.push({ file, output });
  }
}

try {
  if (deploymentTarget) {
    await prepareMacTools();
  }
  for (const [index, asset] of assets.entries()) {
    const missing = [];
    for (const entry of asset.members ?? [asset]) {
      if (entry.resource) {
        keep.add(entry.resource);
      }
      if (!(await matches(destination(entry), entry.sha256))) {
        missing.push(entry);
      }
    }
    if (!missing.length) {
      continue;
    }

    const directory = path.join(staging, String(index));
    await fs.mkdir(directory);
    const archive = path.join(directory, "download");
    await download(asset, archive);

    if (asset.members) {
      extract(archive, asset.url, missing.map((entry) => entry.path), directory);
    }
    for (const entry of missing) {
      const file = entry.path ? path.join(directory, entry.path) : archive;
      if (entry.path && (await sha256(file)) !== entry.sha256) {
        throw new Error(`${entry.path}: SHA-256 не совпадает`);
      }
      if (entry.tool) {
        await fs.chmod(file, 0o755);
      }
      ready.push({ file, output: destination(entry) });
    }
  }

  if (target === hostTarget) {
    const staged = new Map(ready.map(({ file, output }) => [output, file]));
    const executable = (tool) => staged.get(destination({ tool })) ?? destination({ tool });
    for (const tool of ["ffmpeg", "ffprobe"]) {
      const version = execFileSync(executable(tool), ["-version"], {
        encoding: "utf8",
        timeout: 10000,
      });
      const reported = version.match(/^\w+ version n?(\d+\.\d+(?:\.\d+)?)(?=[\s-])/);
      if (reported?.[1] !== manifest.version) {
        throw new Error(`${tool}: ожидалась версия ${manifest.version}, получено ${version.split("\n")[0]}`);
      }
    }

    const decoders = execFileSync(executable("ffmpeg"), ["-hide_banner", "-decoders"], {
      encoding: "utf8",
      timeout: 10000,
    });
    for (const codec of ["ac3", "eac3"]) {
      if (!new RegExp(`\\s${codec}\\s`).test(decoders)) {
        throw new Error(`В FFmpeg отсутствует декодер ${codec}`);
      }
    }
  }

  for (const { file, output } of ready) {
    await fs.rename(file, output);
  }
  for (const file of await fs.readdir(resources)) {
    if (!keep.has(file)) {
      await fs.unlink(path.join(resources, file));
    }
  }

  const metadata = path.join(staging, "manifest.json");
  await fs.writeFile(metadata, `${JSON.stringify({ target, ...manifest }, null, 2)}\n`);
  await fs.rename(metadata, path.join(resources, "manifest.json"));
} finally {
  await fs.rm(staging, { recursive: true, force: true });
}
console.log(`FFmpeg/FFprobe ready: ${target} (${manifest.version}, SHA-256 verified)`);
