// Run: make test-frontend (or pnpm test:frontend).
import assert from 'node:assert/strict';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';

const root = new URL('../../src/', import.meta.url).pathname;
const source = readFileSync(join(root, 'lib/dialog.ts'), 'utf8');
// The module imports the Tauri plugin, which does not load under node; test the pure clamp
// by evaluating just that function with the constants the source declares.
const num = (name) => Number(source.match(new RegExp(`${name} = (\\d+)`))[1]);
const DIALOG_MAX_LINES = num('DIALOG_MAX_LINES');
const DIALOG_MAX_CHARS = num('DIALOG_MAX_CHARS');
const body = source.match(/export function clampDialogText\(text: string\): string \{([\s\S]*?)\n\}/)[1];
const clampDialogText = new Function('DIALOG_MAX_LINES', 'DIALOG_MAX_CHARS', 'text', body)
  .bind(null, DIALOG_MAX_LINES, DIALOG_MAX_CHARS);

test('short dialog text is unchanged', () => {
  assert.equal(clampDialogText('done'), 'done');
  const twelve = Array.from({ length: 12 }, (_, i) => `line ${i}`).join('\n');
  assert.equal(clampDialogText(twelve), twelve);
});

test('a 60-line helm NOTES dump is cut to a dialog that fits, and says how much was cut', () => {
  const dump = ['helm upgrade kagent returned: Release "kagent" has been upgraded.',
    ...Array.from({ length: 60 }, (_, i) => `# notes line ${i} ${'x'.repeat(40)}`)].join('\n');
  const out = clampDialogText(dump);
  assert.ok(out.split('\n').length <= DIALOG_MAX_LINES + 1, 'line bound');
  assert.ok(out.length <= DIALOG_MAX_CHARS + 20, 'char bound');
  assert.ok(out.startsWith('helm upgrade kagent returned:'), 'keeps the start');
  assert.match(out, /… \(\+\d+\)$/);
});

test('one very long line is bounded too', () => {
  const out = clampDialogText('e'.repeat(5000));
  assert.ok(out.length <= DIALOG_MAX_CHARS + 20);
  assert.match(out, /… \(\+4100\)$/);
});

test('only src/lib/dialog.ts imports the dialog plugin', () => {
  const offenders = [];
  const walk = (dir) => {
    for (const name of readdirSync(dir)) {
      const p = join(dir, name);
      if (statSync(p).isDirectory()) walk(p);
      else if (/\.tsx?$/.test(name) && !p.endsWith('lib/dialog.ts')
        && readFileSync(p, 'utf8').includes('@tauri-apps/plugin-dialog')) offenders.push(p.slice(root.length));
    }
  };
  walk(root);
  assert.deepEqual(offenders, [], 'import message/ask/confirm from lib/dialog so text is clamped');
});
