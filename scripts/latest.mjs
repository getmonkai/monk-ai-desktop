// node scripts/latest.mjs <folder with every release file> : signs the packages with the update key on this PC and writes
// latest.json there, the file the installed apps read to update themselves. Upload it with the rest; the release is an
// update only once it is published as Latest. The key is ~/.tauri/monk-ai-updater.key and must never leave this PC.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

const dir = path.resolve(process.argv[2]);
const key = path.join(os.homedir(), '.tauri', 'monk-ai-updater.key');
const tauri = path.join(import.meta.dirname, '..', 'node_modules', '@tauri-apps', 'cli', 'tauri.js');
const version = JSON.parse(fs.readFileSync(new URL('../src-tauri/tauri.conf.json', import.meta.url), 'utf8')).version;
const files = fs.readdirSync(dir);
// The plain name is what an app looks for when it does not know which installer it came from.
const WANT = [
  [['windows-aarch64', 'windows-aarch64-nsis'], `_${version}_arm64-setup.exe`],
  [['windows-x86_64', 'windows-x86_64-nsis'], `_${version}_x64-setup.exe`],
  [['windows-x86_64-msi'], `_${version}_x64_en-US.msi`],
  [['darwin-aarch64'], `_${version}_aarch64.app.tar.gz`],
  [['darwin-x86_64'], `_${version}_x64.app.tar.gz`],
  [['linux-x86_64', 'linux-x86_64-appimage'], `_${version}_amd64.AppImage`],
];
const platforms = {};
for (const [keys, end] of WANT) {
  const name = files.find((f) => f.endsWith(end));
  if (!name) throw new Error(`missing: *${end}`);
  if (/\s/.test(name)) throw new Error(`a space in "${name}": GitHub would rename it`);
  execFileSync(process.execPath, [tauri, 'signer', 'sign', '-f', key, '-p', '', '--app-version', version, path.join(dir, name)], { stdio: ['ignore', 'ignore', 'inherit'] });
  const signature = fs.readFileSync(path.join(dir, `${name}.sig`), 'utf8').trim();
  // The app installs nothing whose signature does not name its version.
  if (!Buffer.from(signature, 'base64').toString().includes(`version:${version}`)) throw new Error(`${name}: the version is not in the signature`);
  for (const k of keys) platforms[k] = { signature, url: `https://github.com/maximaripov/monk-ai-desktop/releases/download/v${version}/${name}` };
}
fs.writeFileSync(path.join(dir, 'latest.json'), JSON.stringify({ version, pub_date: new Date().toISOString(), platforms }, null, 2));
console.log(`latest.json: ${version}, ${Object.keys(platforms).join(', ')}`);
