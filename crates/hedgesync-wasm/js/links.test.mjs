// Link translation through the WASM build: the same rules Vulcan's routes
// use, over a vault this test describes. Run as live.test.mjs.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const wasm = createRequire(import.meta.url)('../pkg/hedgesync_wasm.js');
const options = JSON.stringify({ serverUrl: 'https://md.example/', headerStyle: 'keep-case' });

// Notes by path, bound by note ID; links resolve by file name.
const vault = {
  notes: { 'Plan.md': '# Plan\n', 'Notes.md': '## Next steps\n', 'img/shot.png': '' },
  bound: { 'Notes.md': 'notes' },
  resolve(source, target) {
    const name = target.replace(/\.md$/, '');
    const found = Object.keys(this.notes).filter(p => {
      const bare = p.replace(/\.md$/, '');
      return bare === name || bare.split('/').pop() === name;
    });
    return found.length === 1 ? found[0] : null;
  },
  noteUrl(path) { return this.bound[path] ? `https://md.example/${this.bound[path]}` : null; },
  noteFor(id) { return Object.keys(this.bound).find(p => this.bound[p] === id) ?? null; },
  headingTexts(path) { return path === 'Notes.md' ? JSON.stringify(['Next steps']) : null; },
  linkTarget(source, path) { return path.split('/').pop().replace(/\.md$/, ''); },
  style() { return 'wikilink'; },
  uploadUrl(path) { return path === 'img/shot.png' ? 'https://md.example/uploads/s.png' : null; },
  uploadFile(source, url) { return url === 'https://md.example/uploads/s.png' ? 'img/shot.png' : null; },
};

test('bodies render for HedgeDoc and changes come back as vault links', () => {
  const body = 'See [[Notes#Next steps]] and [[Plan]] ü ![[shot.png|200]]\n';
  const rendered = JSON.parse(wasm.render_links(vault, options, 'Plan.md', body));
  assert.equal(
    rendered.remote,
    'See [Notes > Next steps](https://md.example/notes#Next-steps) and Plan ü ![](https://md.example/uploads/s.png =200x)\n',
  );
  assert.deepEqual(rendered.warnings, []);

  // An untouched line comes back as written; a new link becomes a wikilink.
  const remote = `${rendered.remote}More in [Notes](https://md.example/notes).\n`;
  const host = wasm.pull_links(vault, options, 'Plan.md', rendered.pair, remote);
  assert.equal(host, `${body}More in [[Notes]].\n`);

  const pair = wasm.agree_links(vault, options, 'Plan.md', host, remote);
  assert.equal(wasm.pull_links(vault, options, 'Plan.md', pair, remote), host);
  assert.deepEqual(JSON.parse(wasm.embedded_files(vault, options, 'Plan.md', body)), ['img/shot.png']);
});

test('without a pair the whole text is unrendered', () => {
  assert.equal(
    wasm.pull_links(vault, options, 'Plan.md', '', 'A [x](https://md.example/notes#Next-steps)\n'),
    'A [[Notes#Next steps|x]]\n',
  );
});

test('agree_links diff path, markdown style, header styles, warnings, and errors', () => {
  // Divergent host/remote goes through diff_rendering and keeps untouched lines.
  const pair = wasm.agree_links(vault, options, 'Plan.md', 'Line 1 [[Notes]]\nLine 2\n', 'Line 1 custom\nLine 2\n');
  assert.equal(
    wasm.pull_links(vault, options, 'Plan.md', pair, 'Line 1 custom\nLine 2 edited\n'),
    'Line 1 [[Notes]]\nLine 2 edited\n',
  );

  // Markdown style + gfm headerStyle + warnings for unresolved links.
  const mdVault = { ...vault, style() { return 'markdown'; } };
  const gfm = JSON.stringify({ serverUrl: 'https://md.example/', headerStyle: 'gfm' });
  const rendered = JSON.parse(wasm.render_links(mdVault, gfm, 'Plan.md', '[[Notes#Next steps]] [[Missing]]\n'));
  assert.equal(rendered.remote, '[Notes > Next steps](https://md.example/notes#next-steps) Missing\n');
  assert.equal(rendered.warnings.length, 1);
  assert.equal(
    wasm.pull_links(mdVault, gfm, 'Plan.md', '', '[Notes](https://md.example/notes)\n'),
    '[Notes](Notes.md)\n',
  );

  // Invalid options and pairs throw cleanly.
  assert.throws(() => wasm.render_links(vault, '{}', 'Plan.md', 'x'));
  assert.throws(() => wasm.pull_links(vault, options, 'Plan.md', '{bad', 'x'));
});
