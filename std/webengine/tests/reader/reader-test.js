// SPDX-License-Identifier: Apache-2.0
// reader.js (WB10k) on a sample article: the article alone, then the page back exactly, then on again.
// node std/webengine/tests/reader/reader-test.js <a folder with node_modules/jsdom> std/webengine/src/reader.js \
//   std/webengine/tests/reader/article.html
const path = require('path'), fs = require('fs'), assert = require('assert');
const { JSDOM } = require(path.join(process.argv[2], 'node_modules/jsdom'));
const script = fs.readFileSync(process.argv[3], 'utf8');
const html = fs.readFileSync(process.argv[4], 'utf8');
const dom = new JSDOM(html, { runScripts: 'outside-only', url: 'https://news.example.org/a' });
const w = dom.window, d = w.document;
w.scrollTo = () => {};
const before = d.body.innerHTML;
assert.strictEqual(w.eval(script), true, 'first run: on');
const text = d.body.textContent.replace(/\s+/g, ' ');
assert(/Symbian, the operating system/.test(text) && /reading view for long articles/.test(text), 'article kept');
assert(!/Most read|Privacy|Comment: great|Facebook/.test(text), 'chrome dropped: ' + text);
assert(/Symbian returns on modern phones/.test(text), 'title');
assert(d.querySelector('img[src="photo.jpg"]'), 'lazy image');
assert(!d.querySelector('script'), 'no script in reader body');
assert(Array.from(d.querySelectorAll('head style,link')).every(s => s.id || s.textContent.includes('fbf9f4') || s.getAttribute('media') === 'not all'), 'sheets off');
assert.strictEqual(w.eval(script), false, 'second run: off');
assert.strictEqual(d.body.innerHTML, before, 'page restored');
assert(!d.querySelector('link').hasAttribute('media'), 'media restored');
assert.strictEqual(d.querySelectorAll('head style').length, 1, 'our style gone');
assert.strictEqual(w.eval(script), true, 'third run: on again');
console.log('OK');
