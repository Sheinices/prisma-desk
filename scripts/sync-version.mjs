#!/usr/bin/env node
// Prisma Desktop — десктопный клиент Prisma на Tauri.
// Copyright (C) 2026 Sheinices
//
// SPDX-License-Identifier: AGPL-3.0-only
// This file is part of Prisma Desktop, licensed under the GNU Affero General
// Public License v3.0. See the LICENSE file in the project root for details.

// Единственный источник версии — package.json.
// tauri.conf.json читает её сам ("version": "../package.json"),
// а package-lock.json, Cargo.toml и Cargo.lock подтягиваются этим скриптом:
//   npm run sync:version
// Также запускается автоматически при `npm version <патч|минор|...>`.
// С флагом --check ничего не пишет, а падает, если версии разъехались (для CI).

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const checkOnly = process.argv.includes("--check");
const { version } = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8"));

if (typeof version !== "string" || !/^\d+\.\d+\.\d+(?:-[\w.-]+)?(?:\+[\w.-]+)?$/.test(version)) {
  console.error(`package.json: некорректная версия "${version}"`);
  process.exit(1);
}

function update(file, transform) {
  const filePath = path.join(root, file);
  const before = fs.readFileSync(filePath, "utf8");
  const after = transform(before);
  if (before === after) return;

  if (checkOnly) {
    console.error(`${file}: версия не совпадает с package.json (${version}). Запустите npm run sync:version`);
    process.exitCode = 1;
    return;
  }

  fs.writeFileSync(filePath, after);
  console.log(`${file} → ${version}`);
}

update("package-lock.json", (before) => {
  const lock = JSON.parse(before);
  if (lock.version === version && lock.packages[""].version === version) {
    return before;
  }
  lock.version = version;
  lock.packages[""].version = version;
  return JSON.stringify(lock, null, 2) + "\n";
});

function updateCargoVersion(file, pattern) {
  update(file, (before) => {
    if (!pattern.test(before)) {
      throw new Error(`${file}: отсутствует версия пакета Prisma`);
    }
    return before.replace(pattern, `$1"${version}"`);
  });
}

updateCargoVersion("src-tauri/Cargo.toml", /^(version = )"[^"\r\n]+"/m);
updateCargoVersion("src-tauri/Cargo.lock", /(\[\[package\]\]\r?\nname = "Prisma"\r?\nversion = )"[^"\r\n]+"/);

const tauriConf = JSON.parse(
  fs.readFileSync(path.join(root, "src-tauri", "tauri.conf.json"), "utf8"),
);

if (tauriConf.version !== "../package.json") {
  console.error('src-tauri/tauri.conf.json: поле "version" должно указывать на ../package.json');
  process.exitCode = 1;
}

if (checkOnly && process.env.GITHUB_REF_TYPE === "tag" && process.env.GITHUB_REF_NAME !== `v${version}`) {
  console.error(`Тег ${process.env.GITHUB_REF_NAME} не совпадает с версией приложения v${version}`);
  process.exitCode = 1;
}

if (!process.exitCode) {
  console.log(checkOnly ? `версии совпадают: ${version}` : `версия синхронизирована: ${version}`);
}
