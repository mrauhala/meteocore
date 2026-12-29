// Run with: node --test crates/server/tests/preview.test.cjs
// Exercise a helper of the shipped /preview script.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const app = fs.readFileSync(`${__dirname}/../preview/app.js`, 'utf8');
const source = app.match(/\n    function samePageOriginPath\(url\) \{[\s\S]*?\n    \}\n/)[0];

// #1608: a manifest URL is followed only as a path on the page's origin.
test('samePageOriginPath keeps paths and refuses what a browser reads as another host', () => {
  const samePageOriginPath = vm.runInNewContext(`(() => {${source}; return samePageOriginPath; })()`,
    { URL, window: { location: { origin: 'http://localhost:8000' } } });
  for (const [url, path] of [
    ['http://127.0.0.1:8000/collections/a?f=html', '/collections/a?f=html'],
    ['https://api.example.org/open/edr/collections/a%20b/position', '/open/edr/collections/a%20b/position'],
    ['/collections/a', '/collections/a'],
  ]) assert.equal(samePageOriginPath(url), path);
  for (const url of ['//evil.example/x', '/\\evil.example/x', '/\t/evil.example/x', '/\n/evil.example/x',
    '/\r\\evil.example/x', 'http://127.0.0.1:8000//evil.example/x', 'http://127.0.0.1:8000/\\evil.example/x',
    'javascript:alert(1)', 'collections/a', '', '//', null, undefined, 1]) {
    assert.equal(samePageOriginPath(url), null, JSON.stringify(url));
  }
});
