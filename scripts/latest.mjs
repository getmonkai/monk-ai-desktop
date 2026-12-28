// node scripts/latest.mjs <folder with every release file and its .sig> : writes latest.json there, the file the installed
// apps read to update themselves. Upload it with the rest; the release is an update only once it is published as Latest.
import fs from 'node:fs';
import path from 'node:path';

const dir = process.argv[2];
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
  if (!name || !files.includes(`${name}.sig`)) throw new Error(`missing: *${end} or its .sig`);
  if (/\s/.test(name)) throw new Error(`a space in "${name}": GitHub would rename it`);
  const signature = fs.readFileSync(path.join(dir, `${name}.sig`), 'utf8').trim();
  for (const k of keys) platforms[k] = { signature, url: `https://github.com/maximaripov/monk-ai-desktop/releases/download/v${version}/${name}` };
}
fs.writeFileSync(path.join(dir, 'latest.json'), JSON.stringify({ version, pub_date: new Date().toISOString(), platforms }, null, 2));
console.log(`latest.json: ${version}, ${Object.keys(platforms).join(', ')}`);
