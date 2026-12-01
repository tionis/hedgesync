/**
 * Regenerate crates/hedgesync-core/tests/fixtures/bindings.json from the
 * Obsidian plugin's own code, so the Rust binding parser is checked against
 * the reference. Needs a checkout of obsidian-hedgesync next to this
 * repository (or OBSIDIAN_HEDGESYNC=path).
 *
 *   bun scripts/gen-binding-fixtures.ts
 */
import { plugin } from 'bun';
import { resolve } from 'node:path';

const pluginRoot = process.env.OBSIDIAN_HEDGESYNC ?? resolve(import.meta.dir, '../../obsidian-hedgesync');
// frontmatter.ts imports parseYaml from 'obsidian'; the values here are already parsed.
plugin({
  name: 'obsidian-stub',
  setup(build) {
    build.module('obsidian', () => ({ exports: { parseYaml: () => ({}) }, loader: 'object' }));
  },
});
const { resolveReferenceValue } = await import(`${pluginRoot}/src/frontmatter.ts`);
const { splitMarkdownContent } = await import(`${pluginRoot}/src/markdown.ts`);

const servers = ['https://md.example.org', 'https://md.example.org/', 'https://MD.Example.org:443/pad/', 'http://localhost:3000', '', 'not a url', 'ftp://md.example', 'file:///x', 'mailto:x'];
const values: unknown[] = [
  'https://md.example.org/abc123',
  'https://md.example.org/abc123/',
  'HTTPS://MD.EXAMPLE.ORG/abc123',
  'https://md.example.org:443/abc123',
  'https://md.example.org:8443/abc123',
  'https://md.example.org/pad/abc123',
  'https://md.example.org/abc123?view#heading',
  'https://md.example.org/my%20note',
  'https://md.example.org/caf%C3%A9',
  'https://md.example.org/s/shortid',
  'https://md.example.org/abc123/publish',
  'https://md.example.org/p/shortid',
  'https://md.example.org/pad/s/my%20note',
  'https://md.example.org/abc123/slide?x#y',
  'https://md.example.org/s/abc123/publish',
  'https://md.example.org/publish',
  'https://md.example.org/s',
  'https://md.example.org/s/',
  'https://md.example.org/%E0%A4',
  'https://md.example.org/',
  'https://md.example.org',
  '  https://md.example.org/abc123  ',
  'http://[::1]:3000/abc',
  'abc123',
  '  abc123  ',
  '/abc123/',
  'my note',
  'café/über',
  'a?b#c',
  '',
  '   ',
  null,
  42,
  true,
  ['https://md.example.org/abc'],
  { serverUrl: 'ftp://md.example', noteId: 'abc' },
  { server: 'file:///x', id: 'abc' },
  {},
  { url: 'https://md.example.org/abc' },
  { href: 'https://md.example.org/pad/abc' },
  { link: 'https://md.example.org/abc', noteId: 'ignored' },
  { url: '   ', href: 'https://md.example.org/h' },
  { url: 42, link: 'https://md.example.org/l' },
  { url: 'not a url' },
  { noteId: 'abc' },
  { id: 'abc' },
  { noteId: '  ', id: 'fallback' },
  { noteId: 'abc', serverUrl: 'https://other.example/' },
  { noteId: 'abc', server: 'https://other.example/x/' },
  { noteId: 'abc', serverUrl: '', server: 'https://second.example' },
  { noteId: 'abc', serverUrl: 'nope' },
  { noteId: 'a b', server: 'http://h:80/p' },
  { noteId: '///' },
  { title: 'no link' },
];

const cases = [];
for (const server of servers) {
  for (const value of values) {
    let expected;
    try {
      expected = { ok: resolveReferenceValue(value, server) };
    } catch (e) {
      expected = { error: (e as { code?: string }).code ?? 'error' };
    }
    cases.push({ value, defaultServer: server, expected });
  }
}

const markdown = [
  '---\nhedgedoc: x\n---\n# Hi\n', '# No front matter', '---\n---\ntext', '---\na: 1\n---',
  '---\r\na: 1\r\n---\r\nx', '--- \t\na: 1\n---  \nbody', '---\na: 1\n', '----\na: 1\n---\nx',
  '---\na: 1\n--- x\n---\nbody', 'x\n---\na: 1\n---\n', '---\na: |\n  ---\n---\nbody', '', '---', '---\n',
  '---\n---', '﻿---\na: 1\n---\nx', '---\na: 1\n---\n\n---\nb: 2\n---\n',
];
const splits = markdown.map(m => ({ markdown: m, expected: splitMarkdownContent(m) }));

const out = resolve(import.meta.dir, '../crates/hedgesync-core/tests/fixtures/bindings.json');
await Bun.write(out, JSON.stringify({ generatedFrom: 'obsidian-hedgesync src/frontmatter.ts, src/markdown.ts', cases, splits }, null, 1) + '\n');
console.log(`${cases.length} binding cases, ${splits.length} splits -> ${out}`);
