#!/usr/bin/env node
// Скачивает и проверяет внешние зависимости проекта из dependencies.json.
// Сейчас это APKEditor.jar из REAndroid/APKEditor: без него не работают
// разбор dex, ресурсов и сборка apk.
import { createHash } from 'node:crypto';
import { mkdir, readFile, rename, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const manifest = JSON.parse(await readFile(join(root, 'dependencies.json'), 'utf8'));
const tools = Array.isArray(manifest.tools) ? manifest.tools : [];
const force = process.argv.includes('--force');

async function fileHash(path) {
  return createHash('sha256').update(await readFile(path)).digest('hex');
}

for (const tool of tools) {
  const dest = join(root, tool.path);

  if (!force) {
    try {
      if ((await fileHash(dest)) === tool.sha256) {
        console.log(`${tool.name} ${tool.version}: ok (${tool.path})`);
        continue;
      }
    } catch {
      // Файла ещё нет или он не читается — скачаем заново.
    }
  }

  console.log(`${tool.name} ${tool.version}: downloading ${tool.url}`);
  const response = await fetch(tool.url);
  if (!response.ok) {
    throw new Error(`${tool.name}: HTTP ${response.status} for ${tool.url}`);
  }
  const bytes = Buffer.from(await response.arrayBuffer());
  const digest = createHash('sha256').update(bytes).digest('hex');
  if (digest !== tool.sha256) {
    throw new Error(
      `${tool.name}: checksum mismatch (got ${digest}, expected ${tool.sha256})`,
    );
  }

  await mkdir(dirname(dest), { recursive: true });
  const temp = `${dest}.tmp`;
  await writeFile(temp, bytes);
  await rename(temp, dest);
  console.log(`${tool.name} ${tool.version}: saved ${tool.path}`);
}
