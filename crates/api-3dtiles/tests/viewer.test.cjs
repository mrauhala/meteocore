// Run with: node --test crates/api-3dtiles/tests/viewer.test.cjs
// Exercise the shipped script with delayed metadata/content events. No WebGL
// mock claims to validate rendering; these tests cover scheduling and state.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const html = fs.readFileSync(`${__dirname}/../viewer/index.html`, 'utf8');
// The script without its two start calls; each harness starts CesiumJS itself.
const shipped = fs.readFileSync(`${__dirname}/../viewer/viewer.js`, 'utf8');
const script = shipped.replace(/loadCesium\(\);\s*loadCollections\(\);\s*$/, '');
assert.notEqual(script, shipped, 'viewer.js no longer ends with its start calls');

class Event {
  listeners = new Set();
  addEventListener(fn) { this.listeners.add(fn); return () => this.listeners.delete(fn); }
  fire(value) { for (const fn of [...this.listeners]) fn(value); }
}
class Resource {
  constructor(options) { this.url = options.url; this.headers = {}; }
  clone(result) { return Object.assign(result || new Resource({url: this.url}), {url: this.url, headers: this.headers}); }
  getDerivedResource() { return this.clone(); }
}
class Tileset {
  root = { contentReady: false };
  tileLoad = new Event();
  tileFailed = new Event();
  tileUnload = new Event();
  dead = false;
  constructor(url, options) { this.url = url; Object.assign(this, options); }
  complete() { this.root.contentReady = true; this.tileLoad.fire(this.root); }
  fail() { this.tileFailed.fire({ message: '404 no echo' }); }
  isDestroyed() { return this.dead; }
  destroy() { this.dead = true; }
}
class Element {
  options = [];
  listeners = new Map();
  style = {};
  attributes = {};
  classes = new Set();
  classList = { contains: c => this.classes.has(c), toggle: (c, on) => on ? this.classes.add(c) : this.classes.delete(c) };
  selectors = new Map();
  _value = '';
  set innerHTML(_) { this.options = []; this._value = ''; }
  set textContent(v) { this._text = v; if (v === '') this.options = []; }
  get textContent() { return this._text; }
  set value(v) { this._value = v; }
  get value() { return this._value; }
  set selectedIndex(i) { this._value = this.options[i].value; }
  get children() { return this.options; }
  appendChild(o) { this.options.push(o); if (!this._value) this._value = o.value || ''; }
  insertBefore(o) { this.options.push(o); }
  addEventListener(name, fn) { this.listeners.set(name, fn); }
  setAttribute(name, value) { this.attributes[name] = value; }
  querySelector(selector) {
    if (!this.selectors.has(selector)) this.selectors.set(selector, new Element());
    return this.selectors.get(selector);
  }
}
const tick = () => new Promise(resolve => setImmediate(resolve));
async function until(predicate) {
  for (let i = 0; i < 100; i++) { if (predicate()) return; await tick(); }
  assert.fail('asynchronous state did not settle');
}
function harness(t, metadataTimeout = null, { search = '', cesium = true, cesiumTimeout = null } = {}) {
  const elements = new Map(), created = [], primitives = new Set(), timers = new Set(), intervals = [], urls = [];
  const head = new Element();
  // `draw()` runs the pending animation frames, `visibility(hidden)` hides or
  // shows the page as a browser does.
  let nextFrame = 0;
  const animation = new Map(), visibility = new Set();
  const draw = () => { const due = [...animation.values()]; animation.clear(); for (const fn of due) fn(); };
  const setHidden = hidden => { document.hidden = hidden; for (const fn of [...visibility]) fn(); };
  const document = { hidden: false, head,
    addEventListener(name, fn) { if (name === 'visibilitychange') visibility.add(fn); },
    removeEventListener(name, fn) { visibility.delete(fn); }, createElement: () => new Element(),
    getElementById(id) { if (!elements.has(id)) elements.set(id, new Element()); return elements.get(id); } };
  const layers = [];
  const viewer = { imageryLayers: { add(layer) { layers.push(layer); return layer; } }, scene: { globe: {}, requestRender() {}, primitives: {
    add(ts) { primitives.add(ts); return ts; },
    remove(ts) { const found = primitives.delete(ts); if (found) ts.destroy(); return found; },
  } }, zoomTo: async () => true };
  const context = vm.createContext({ document, URLSearchParams, URL, AbortController, DOMException,
    location: { search, pathname: '/3dtiles/viewer', origin: 'https://test', href: `https://test/3dtiles/viewer${search}` },
    history: { state: null, replaceState(state, title, url) { urls.push(url); } },
    console: { error() {}, warn() {} },
    setTimeout(fn, ms) { const id = setTimeout(fn, ms); timers.add(id); return id; },
    clearTimeout(id) { clearTimeout(id); timers.delete(id); },
    setInterval(fn, ms) { intervals.push({fn, ms}); return intervals.length; },
    clearInterval(id) { if (intervals[id - 1]) intervals[id - 1].cleared = true; },
    requestAnimationFrame(fn) { animation.set(++nextFrame, fn); return nextFrame; },
    cancelAnimationFrame(id) { animation.delete(id); },
    fetch: async () => ({ok: true, json: async () => ({})}),
    Cesium: { Resource, Viewer: function (id, options) { layers.push(options.baseLayer); return viewer; },
      ImageryLayer: class { constructor(provider) { this.provider = provider; } },
      UrlTemplateImageryProvider: class { constructor(options) { Object.assign(this, options); } },
      Credit: class { constructor(html, showOnScreen) { Object.assign(this, { html, showOnScreen }); } },
      Color: { BLACK: {} }, Math: { toRadians: x => x }, HeadingPitchRange: class {}, Cesium3DTileStyle: class {},
      Cesium3DTileset: { fromUrl: async (resource, options) => {
        // Cesium clones Resource twice before fetchJson: fromUrl and loadJson.
        const copy = resource.getDerivedResource().getDerivedResource();
        await copy.fetchJson();
        const ts = new Tileset(copy.url, options); created.push(ts); return ts;
      } } },
  });
  const Cesium = context.Cesium;
  if (!cesium) delete context.Cesium;
  let source = script;
  if (metadataTimeout !== null) source = source.replace('const FRAME_LOAD_TIMEOUT_MS = 120000;', `const FRAME_LOAD_TIMEOUT_MS = ${metadataTimeout};`);
  if (cesiumTimeout !== null) source = source.replace('const CESIUM_TIMEOUT_MS = 12000;', `const CESIUM_TIMEOUT_MS = ${cesiumTimeout};`);
  vm.runInContext(source + '\nloadCesium();', context);
  const run = code => vm.runInContext(code, context);
  run(`$coll.value = 'A'; metaCollection = 'A'; $qty.value = 'DBZH'; $rep.value = 'points'; $num.value = '5'; $res.value = 'med';`);
  t.after(() => { run('frameController?.abort()'); for (const timer of timers) clearTimeout(timer); });
  // The CesiumJS tag the page inserts (`cesium: false` leaves it pending).
  const cesiumScript = () => head.options.find(e => typeof e.src === 'string' && e.src.endsWith('/Cesium.js'));
  return { context, run, created, primitives, elements, intervals, urls, head, layers, Cesium, cesiumScript, draw, setHidden, animation };
}
async function finishFrames(h, promise) {
  let done = false;
  promise.finally(() => { done = true; });
  await until(() => {
    for (const ts of h.created) if (h.primitives.has(ts) && !ts.dead && !ts.root.contentReady) ts.complete();
    return done;
  });
  await promise;
}

test('the basemap is the dark gray canvas under its place names, credited, to its last level', t => {
  const providers = harness(t).layers.map(layer => layer.provider);
  // The service's tile path is z/y/x.
  assert.deepEqual(providers.map(p => p.url), ['Base', 'Reference'].map(name =>
    `https://services.arcgisonline.com/ArcGIS/rest/services/Canvas/World_Dark_Gray_${name}/MapServer/tile/{z}/{y}/{x}`));
  for (const p of providers) {
    assert.equal(p.maximumLevel, 16);
    assert.equal(p.credit.showOnScreen, true);
    assert.match(p.credit.html, /^Powered by Esri \| Esri, HERE, Garmin, © OpenStreetMap contributors, and the GIS user community$/);
  }
});

test('content readiness bounds preloads and playback; metadata alone is not a frame', async t => {
  const h = harness(t);
  h.run(`times = Array.from({length: 12}, (_, i) => 't' + i); frameIdx = 11;`);
  const loading = h.run('loadFrames(true)');
  await until(() => h.created.length === 6);
  await tick();
  assert.equal(h.created.length, 6);
  assert.equal(h.run('frames.filter(Boolean).length'), 0);
  h.run('startPlaying()');
  assert.equal(h.run('playing'), false);
  h.created[0].complete();
  await until(() => h.created.length === 7);
  assert.equal(h.run('frames.filter(Boolean).length'), 1);
  await finishFrames(h, loading);
  assert.equal(h.run('frames.filter(Boolean).length'), 12);
  assert.equal(h.run('tileCache.size'), 12);
  assert.ok(h.created.every(ts => !ts.preloadWhenHidden));
});

test('content failures leave no playable or cached frame and remove listeners', async t => {
  const h = harness(t);
  h.run(`times = ['a', 'b'];`);
  const loading = h.run('loadFrames()');
  await until(() => h.created.length === 2);
  for (const ts of h.created) ts.fail();
  await loading;
  assert.equal(h.run('frames.filter(Boolean).length'), 0);
  assert.equal(h.run('tileCache.size'), 0);
  assert.equal(h.primitives.size, 0);
  assert.ok(h.created.every(ts => ts.dead && ts.tileLoad.listeners.size === 1 && ts.tileFailed.listeners.size === 0));
  assert.equal(h.elements.get('status').textContent, 'no data for this selection');
});

test('switching controls aborts metadata before reusing the six shared slots', async t => {
  const h = harness(t), pending = [];
  let active = 0, peak = 0, aborted = 0;
  h.context.fetch = (url, {signal}) => new Promise((resolve, reject) => {
    active++; peak = Math.max(peak, active);
    const cancel = () => { active--; aborted++; reject(signal.reason); };
    signal.addEventListener('abort', cancel, {once:true});
    pending.push(() => {
      if (signal.aborted) return;
      signal.removeEventListener('abort', cancel); active--;
      resolve({ok:true, json:async()=>({})});
    });
  });
  h.run(`times = Array.from({length: 8}, (_, i) => 't' + i);`);
  const old = h.run('loadFrames()');
  await until(() => pending.length === 6);
  const latest = h.run(`$qty.value = 'TH'; loadFrames()`);
  await old;
  await until(() => pending.length === 12);
  assert.equal(aborted, 6);
  assert.equal(peak, 6);
  assert.equal(h.created.length, 0);
  pending.splice(0).forEach(resolve => resolve());
  await until(() => h.primitives.size === 6);
  for (const ts of h.created) ts.complete();
  await until(() => pending.length === 2);
  pending.splice(0).forEach(resolve => resolve());
  await finishFrames(h, latest);
  assert.equal(h.run('frames.filter(Boolean).length'), 8);
  assert.equal(active, 0);
});

test('stalled metadata times out, aborts its fetch, and leaves the queue usable', async t => {
  const h = harness(t, 20);
  let aborted = 0;
  h.context.fetch = (url, {signal}) => new Promise((_, reject) => {
    signal.addEventListener('abort', () => { aborted++; reject(signal.reason); }, {once:true});
  });
  h.run(`times = ['a','b','c','d','e','f'];`);
  await h.run('loadFrames()');
  await until(() => h.run('activeFrameLoads') === 0);
  assert.equal(aborted, 6);
  assert.equal(h.created.length, 0);
  assert.equal(h.run('tileCache.size'), 0);
  h.context.fetch = async () => ({ok:true, json:async()=>({})});
  await finishFrames(h, h.run('loadFrames()'));
  assert.equal(h.run('frames.filter(isFrameReady).length'), 6);
});

// #518: a browser runs no animation frame for a hidden window, and CesiumJS
// asks for content from its render loop only.
test('a hidden window says it is paused, and its time does not count against the frame timeout', async t => {
  const h = harness(t, 40);
  const status = h.elements.get('status');
  h.run(`times = ['a', 'b'];`);
  const loading = h.run('loadFrames()');
  await until(() => h.primitives.size === 2);
  assert.match(status.textContent, /^loading 0\/2 frames/);
  h.setHidden(true);
  assert.match(status.textContent, /^paused: .*bring the viewer to the front to load$/);
  await new Promise(resolve => setTimeout(resolve, 120));
  assert.ok(h.created.every(ts => !ts.dead), 'no frame failed while hidden');
  // Back in front: loading again, with the whole timeout ahead.
  h.context.fetch = async () => ({ ok: true, json: async () => ({ times: ['a', 'b'] }) });
  h.setHidden(false);
  assert.match(status.textContent, /^loading 0\/2 frames/);
  h.created[0].complete();
  await until(() => h.run('frames.filter(isFrameReady).length') === 1);
  // The other frame never answers in a drawn window: that is a timeout.
  await loading;
  assert.ok(h.created[1].dead);
  assert.equal(h.animation.size, 0, 'the watch ends with the load');
  assert.ok(h.intervals.filter(i => i.ms === 500).every(i => i.cleared));
});

test('a visible window without animation frames counts as paused after four checks', async t => {
  const h = harness(t);
  const status = h.elements.get('status');
  h.run(`times = ['a'];`);
  const loading = h.run('loadFrames()');
  await until(() => h.primitives.size === 1);
  const check = h.intervals.find(i => i.ms === 500).fn;
  for (let i = 0; i < 3; i++) check();
  h.draw(); // a slow renderer still draws: start counting again
  for (let i = 0; i < 3; i++) check();
  assert.match(status.textContent, /^loading/);
  check();
  assert.match(status.textContent, /^paused/);
  h.draw();
  assert.match(status.textContent, /^loading/);
  await finishFrames(h, loading);
  assert.doesNotMatch(status.textContent, /paused|loading/);
});

test('a load started in a hidden window is paused from the start; a superseded one stops watching', async t => {
  const h = harness(t);
  h.run(`times = ['a'];`);
  h.setHidden(true);
  h.run('loadFrames()');
  assert.match(h.elements.get('status').textContent, /^paused/);
  h.run(`$qty.value = 'TH'`);
  const latest = h.run('loadFrames()');
  assert.equal(h.animation.size, 1);
  assert.deepEqual(h.intervals.filter(i => i.ms === 500).map(i => !!i.cleared), [true, false]);
  h.context.document.hidden = false;
  await finishFrames(h, latest);
  assert.equal(h.animation.size, 0);
});

test('late metadata from radar A cannot overwrite radar B', async t => {
  const h = harness(t), replies = new Map(), loads = [];
  h.context.fetch = url => new Promise(resolve => replies.set(url, resolve));
  h.context.captureLoad = () => loads.push(h.run('metaCollection + ":" + times.join(",")'));
  h.run('loadFrames = async () => captureLoad()');
  const a = h.run('loadCollectionMeta(true)');
  const b = h.run(`$coll.value = 'B'; loadCollectionMeta(true)`);
  replies.get('https://test/3dtiles/collections/B')({ok:true, json:async()=>({times:['B-time']})});
  await b;
  replies.get('https://test/3dtiles/collections/A')({ok:true, json:async()=>({times:['A-time']})});
  await a;
  assert.deepEqual(loads, ['B:B-time']);
  assert.equal(h.run('times[0]'), 'B-time');
});

test('manifest refresh fetches only new frames, follows latest, and preserves a historical seek', async t => {
  const h = harness(t);
  h.run(`times = ['a', 'b']; frameIdx = 1;`);
  await finishFrames(h, h.run('loadFrames()'));
  const original = h.run('frames[0]');
  h.context.fetch = async () => ({ok:true, json:async()=>({times:['a','b','c']})});
  await finishFrames(h, h.run('refreshCollectionTimes()'));
  assert.equal(h.created.length, 3);
  assert.equal(h.run('frames[0]'), original);
  assert.equal(h.run('frameTimes[frameIdx]'), 'c');
  h.run('showFrame(0)');
  h.context.fetch = async () => ({ok:true, json:async()=>({times:['b','c','d']})});
  await finishFrames(h, h.run('refreshCollectionTimes()'));
  assert.equal(h.created.length, 4);
  assert.equal(h.run('frameTimes[frameIdx]'), 'b'); // retired seek clamps to oldest retained
  assert.equal(h.intervals[0].ms, 60000);
});

test('a manifest response racing a collection change is ignored', async t => {
  const h = harness(t); let reply;
  h.run(`times = ['a']; frameTimes = ['a'];`);
  h.context.fetch = () => new Promise(resolve => { reply = resolve; });
  const refresh = h.run('refreshCollectionTimes()');
  h.run(`++metadataToken; $coll.value = 'B'; metaCollection = 'B'; times = ['B-time'];`);
  reply({ok:true, json:async()=>({times:['old-A','new-A']})});
  await refresh;
  assert.equal(h.run('times[0]'), 'B-time');
  assert.equal(h.created.length, 0);
});


test('manifest refresh retains the fetched point floor after client-side filtering', async t => {
  const h = harness(t);
  h.run(`times = ['a', 'b']; frameIdx = 1;`);
  await finishFrames(h, h.run('loadFrames()'));
  const first = h.run('frames[0]');
  h.run(`$num.value = '20'; pointsClientFilter()`);
  h.context.fetch = async () => ({ok:true, json:async()=>({times:['a','b','c']})});
  await finishFrames(h, h.run('refreshCollectionTimes()'));
  assert.equal(h.created.length, 3);
  assert.equal(h.run('frames[0]'), first);
  assert.equal(h.run('pointsStyleMin'), 20);
  assert.equal(h.run('pointsFetchFloor'), 5);
  assert.match(h.created[2].url, /min_value=5/);
});


test('an evicted root is no longer playable and is fetched again on reuse', async t => {
  const h = harness(t);
  h.run(`times = ['a', 'b'];`);
  await finishFrames(h, h.run('loadFrames()'));
  const evicted = h.run('frames[0]');
  evicted.tileUnload.fire(evicted.root);
  assert.equal(h.run('nextLoadedFrame(0)'), 1);
  await finishFrames(h, h.run('loadFrames()'));
  assert.equal(h.created.length, 3);
  assert.ok(evicted.dead);
  assert.equal(h.run('frames.filter(isFrameReady).length'), 2);
});


test('pausing during a manifest fill is not undone when new content finishes', async t => {
  const h = harness(t);
  h.run(`times = ['a', 'b']; frameIdx = 1;`);
  await finishFrames(h, h.run('loadFrames()'));
  h.run('startPlaying()');
  h.context.fetch = async () => ({ok:true, json:async()=>({times:['a','b','c']})});
  const refresh = h.run('refreshCollectionTimes()');
  await until(() => h.created.length === 3 && h.primitives.size === 3);
  assert.equal(h.run('playing'), true);
  h.elements.get('play').listeners.get('click')();
  assert.equal(h.run('playing'), false);
  await finishFrames(h, refresh);
  assert.equal(h.run('playing'), false);
});

// A crafted link must not make a served viewer fetch and render another
// server's volumes as ours (CodeQL js/client-side-request-forgery): `?base`
// selects a path on the viewer's own origin, nothing else.
test('?base selects a path on the viewer origin only', () => {
  const start = script.indexOf('const params = new URLSearchParams(location.search);');
  const end = script.indexOf('\n', script.indexOf('const BASE ='));
  assert.ok(start >= 0 && end > start, 'base resolution block not found');
  const resolve = (search, origin = 'https://test', pathname = '/3dtiles/viewer') => {
    const context = vm.createContext({ URLSearchParams, URL, location: { search, origin, pathname }, console: { warn() {} } });
    return vm.runInContext(`${script.slice(start, end)}\nBASE`, context);
  };
  assert.equal(resolve(''), 'https://test/3dtiles');
  assert.equal(resolve('?base=/proxy/3dtiles/'), 'https://test/proxy/3dtiles');
  assert.equal(resolve('?base=https://test/other/3dtiles'), 'https://test/other/3dtiles');
  for (const foreign of ['https://attacker.example/3dtiles', '//attacker.example/3dtiles', 'javascript:alert(1)']) {
    assert.equal(resolve(`?base=${encodeURIComponent(foreign)}`), 'https://test/3dtiles', foreign);
  }
  // #772: a query string or fragment in `base` cannot move the appended
  // collection path out of the request path, credentials never survive,
  // and dot segments normalise. Only origin + path are kept.
  for (const [base, want] of [
    ['/triage-probe?ignored=', 'https://test/triage-probe'],
    ['/triage-probe#ignored', 'https://test/triage-probe'],
    ['https://test/triage-probe?ignored=#x', 'https://test/triage-probe'],
    ['https://user:secret@test/proxy/3dtiles', 'https://test/proxy/3dtiles'],
    ['/a/b/../../proxy/./3dtiles/', 'https://test/proxy/3dtiles'],
  ]) {
    const got = resolve(`?base=${encodeURIComponent(base)}`);
    assert.equal(got, want, base);
    assert.equal(new URL(`${got}/collections`).pathname.endsWith('/collections'), true, base);
  }
  // Another port is another origin.
  assert.equal(resolve(`?base=${encodeURIComponent('https://test:8443/3dtiles')}`), 'https://test/3dtiles');
  // Opened from disk (opaque origin): the fixed public instance, no override.
  assert.equal(
    resolve('?base=https://attacker.example', 'null', '/Users/x/viewer/index.html'),
    'https://meteocore.app.meteo.fi/3dtiles'
  );
});

// #1137: the collection documents the viewer reads, with a unit, a legend and a
// suggested floor per quantity.
const stops = (min, max) => [{ value: min, color: '#000000' }, { value: max, color: '#ffffff' }];
const reflectivity = { id: 'DBZH', label: 'Reflectivity', unit: 'dBZ', min_value: 5,
  legend: { title: 'Reflectivity', unit: 'dBZ', min: 0, max: 70, stops: stops(0, 70) } };
const reflectivityTH = { ...reflectivity, id: 'TH', label: 'Total reflectivity' };
const velocity = { id: 'VRADH', label: 'Radial velocity', unit: 'm/s', min_value: null,
  legend: { title: 'Radial velocity', unit: 'm/s', min: -48, max: 48, stops: stops(-48, 48) } };
const correlation = { id: 'RHOHV', label: 'Correlation coefficient', unit: '', min_value: null,
  legend: { title: 'Correlation coefficient', unit: '', min: 0, max: 1, stops: stops(0, 1) } };
const volumeTimes = ['2026-05-15T00:00:00Z', '2026-05-15T00:05:00Z', '2026-05-15T00:10:00Z'];
function serve(h, docs) {
  h.context.fetch = async url => {
    const path = new URL(url).pathname;
    const body = docs[path];
    return body ? { ok: true, json: async () => body } : { ok: true, json: async () => ({}) };
  };
}
const optionTexts = element => element.options.map(o => o.textContent);
const legendTicks = h => h.elements.get('legend').querySelector('.lticks').children.map(c => c.textContent);

// #1137: a CDN host that silently drops packets must not hold the page blank.
// Nothing in the page blocks on CesiumJS: the page's own styles come first, and
// the CDN script and stylesheet are inserted by viewer.js, with their SRI.
test('the page never blocks on the CesiumJS CDN', async t => {
  const head = html.slice(0, html.indexOf('</head>'));
  assert.ok(!/<script[^>]*src=/i.test(head), 'no parser-blocking script in <head>');
  assert.ok(!/<link[^>]*stylesheet/i.test(html), 'no render-blocking CDN stylesheet tag');
  assert.match(html, /<script src="viewer\.js"><\/script>\s*<\/body>/, 'viewer.js runs after the body is parsed');
  const h = harness(t, null, { cesium: false });
  const script = h.cesiumScript();
  assert.ok(script, 'CesiumJS inserted');
  assert.match(script.integrity, /^sha384-/);
  assert.equal(script.crossOrigin, 'anonymous');
  const style = h.head.options.find(e => e.rel === 'stylesheet');
  assert.match(style.href, /^https:\/\/cesium\.com\/.*\/widgets\.css$/);
  assert.match(style.integrity, /^sha384-/);
  assert.equal(style.crossOrigin, 'anonymous');
});

test('without CesiumJS the page still fills the selects and links every collection', async t => {
  const h = harness(t, null, { cesium: false });
  serve(h, {
    '/3dtiles/collections': { collections: [
      { id: 'A', title: 'Radar A', links: [
        { rel: 'related', type: 'text/html', href: 'https://test/collections/A?f=html', title: 'Collection page' }] },
      { id: 'B', title: 'Radar B', links: [
        { rel: 'related', type: 'text/html', href: 'javascript:alert(1)', title: 'Collection page' }] },
    ] },
    '/3dtiles/collections/A': { quantities: [reflectivity, velocity], representations: ['points'], times: volumeTimes },
  });
  await h.run('loadCollections()');
  assert.deepEqual(optionTexts(h.elements.get('coll')), ['Radar A', 'Radar B']);
  assert.deepEqual(optionTexts(h.elements.get('qty')), ['Reflectivity', 'Radial velocity']);
  // Still within its time: no panel yet, the status line says what is pending.
  assert.notEqual(h.elements.get('fallback').hidden, false);
  assert.equal(h.elements.get('status').textContent, 'loading the 3D library…');
  // The CDN refuses (or the SRI check fails): the panel, at once.
  h.cesiumScript().listeners.get('error')();
  assert.equal(h.elements.get('fallback').hidden, false);
  assert.equal(h.elements.get('fallbackTitle').textContent, '3D library could not be loaded');
  assert.equal(h.elements.get('status').className, 'err');
  assert.match(h.elements.get('fallbackText').textContent, /The volumes are still served:$/);
  const [a, b] = h.elements.get('fallbackList').children;
  assert.equal(a.children[0].textContent, 'Radar A');
  assert.deepEqual(a.children.slice(1).map(l => [l.textContent, l.href]), [
    ['3D Tiles JSON', 'https://test/3dtiles/collections/A'],
    ['Collection page', 'https://test/collections/A?f=html'],
  ]);
  // A link that is not http(s) is shown but never made clickable.
  assert.equal(b.children[2].href, undefined);
  assert.equal(h.elements.get('legend').hidden, true);
  assert.equal(h.run('FrameResource'), null);
});

test('a collection list the server refuses is an error, never an empty server', async t => {
  const h = harness(t, null, { cesium: false });
  h.context.fetch = async () => ({ ok: false, status: 503, json: async () => ({ error: 'server busy' }) });
  await h.run('loadCollections()');
  const status = h.elements.get('status');
  assert.match(status.textContent, /503/);
  assert.doesNotMatch(status.textContent, /no 3D-Tiles collections/);
  assert.equal(status.className, 'err');
  // CesiumJS fails too: the panel does not promise volumes it cannot list.
  h.cesiumScript().listeners.get('error')();
  assert.equal(h.elements.get('fallback').hidden, false);
  assert.equal(h.elements.get('fallbackList').children.length, 0);
  assert.match(h.elements.get('fallbackText').textContent, /needs CesiumJS/);
  assert.doesNotMatch(h.elements.get('fallbackText').textContent, /still served/);
  assert.match(h.elements.get('fallbackText').textContent, /list of volumes could not be read/);
});

test('a CDN that never answers shows the fallback after the timeout; a late CesiumJS still starts the view', async t => {
  const h = harness(t, null, { cesium: false, cesiumTimeout: 20 });
  serve(h, {
    '/3dtiles/collections': { collections: [{ id: 'A', title: 'Radar A', links: [] }] },
    '/3dtiles/collections/A': { quantities: [reflectivity], representations: ['points'], times: volumeTimes },
  });
  await h.run('loadCollections()');
  const fallback = h.elements.get('fallback');
  assert.notEqual(fallback.hidden, false);
  await new Promise(resolve => setTimeout(resolve, 60));
  assert.equal(fallback.hidden, false);
  assert.equal(h.elements.get('fallbackTitle').textContent, '3D library has not loaded');
  assert.equal(h.elements.get('status').textContent, '3D library has not loaded');
  assert.deepEqual(h.elements.get('fallbackList').children.map(li => li.children[0].textContent), ['Radar A']);
  assert.deepEqual(optionTexts(h.elements.get('coll')), ['Radar A']);
  assert.equal(h.created.length, 0);
  // CesiumJS arrives after all: the panel goes and the selected volume loads.
  h.context.Cesium = h.Cesium;
  h.cesiumScript().listeners.get('load')();
  assert.equal(fallback.hidden, true);
  assert.notEqual(h.run('FrameResource'), null);
  await until(() => {
    for (const ts of h.created) if (h.primitives.has(ts) && !ts.dead && !ts.root.contentReady) ts.complete();
    return h.run('frames.filter(isFrameReady).length') === volumeTimes.length;
  });
  assert.ok(h.created.every(ts => /collections\/A\/tileset\.json\?quantity=DBZH&min_value=5/.test(ts.url)));
  assert.equal(h.elements.get('status').textContent, 'Reflectivity · Point cloud · ≥ 5 dBZ · Radar A');
});

// #1608: a stop's colour goes into a CSS value, so only `#rrggbb[aa]` does.
test('the legend draws only hex colours', async t => {
  const h = harness(t);
  h.run('loadFrames = async () => {}');
  const load = async colors => {
    const legend = { ...reflectivity.legend, stops: colors.map((color, i) => ({ value: i * 35, color })) };
    serve(h, { '/3dtiles/collections/A': { legend, times: volumeTimes, quantities: [{ ...reflectivity, legend }], representations: ['points'] } });
    await h.run('loadCollectionMeta(true)');
  };
  const bar = h.elements.get('legend').querySelector('.lbar');
  await load(['#000000', 'red, url(https://evil.example/x)', '#FFFFFF80']);
  assert.equal(h.elements.get('legend').hidden, false);
  assert.equal(bar.style.background, 'linear-gradient(to top, #000000 0.0%, #FFFFFF80 100.0%)');
  await load(['red', undefined]);
  assert.equal(h.elements.get('legend').hidden, true);
});

// #374: a malformed legend colour must not reach the GLSL as "NaN", and must be
// reported once instead of reloading the volume on every change of the field.
test('a voxel shader that cannot be built is reported without reloading the volume', async t => {
  const h = harness(t);
  h.Cesium.CustomShader = class { constructor(options) { Object.assign(this, options); } };
  assert.equal(h.run(`hexToGlslVec3('#ff0080')`), 'vec3(1.0000,0.0000,0.5020)');
  assert.equal(h.run(`hexToGlslVec3('#ff008040')`), 'vec3(1.0000,0.0000,0.5020)');
  for (const bad of ['red', '#fff', '#ff00zz', '#1g1g1g', '', null]) {
    h.context.bad = bad;
    assert.throws(() => h.run('hexToGlslVec3(bad)'), /invalid legend colour/, String(bad));
  }
  h.run(`$rep.value = currentRep = 'voxels'; voxelPrimitive = {}; let loads = 0; loadFrames = async () => { loads++; };
    legendData = { min: 0, max: 70, stops: [{ color: '#000000' }, { color: '#ffffff' }] }; onNumCommit();`);
  assert.match(h.run('voxelPrimitive.customShader.fragmentShaderText'), /vec3\(1\.0000,1\.0000,1\.0000\)/);
  assert.equal(h.elements.get('status').className, '');
  h.run(`legendData.stops[1].color = 'white'; onNumCommit();`);
  assert.equal(h.elements.get('status').textContent, 'voxels unavailable — invalid legend colour: white');
  assert.equal(h.elements.get('status').className, 'err');
  assert.equal(h.run('loads'), 0);
});

test('a quantity relabels the filter in its own unit and rebuilds the legend', async t => {
  const h = harness(t);
  serve(h, { '/3dtiles/collections/A': { legend: reflectivity.legend, times: volumeTimes,
    quantities: [reflectivity, reflectivityTH, velocity, correlation], representations: ['points', 'isosurface', 'echotop', 'voxels'] } });
  h.run('loadFrames = async () => {}');
  await h.run('loadCollectionMeta(true)');
  const label = h.elements.get('numLabel'), num = h.elements.get('num'), rep = h.elements.get('rep');
  const legendTitle = h.elements.get('legend').querySelector('.ltitle');
  assert.equal(label.textContent, 'min dBZ');
  assert.equal(num.value, '5');
  assert.equal(legendTitle.textContent, 'Reflectivity (dBZ)');
  assert.deepEqual(legendTicks(h), ['0', '10', '20', '30', '40', '50', '60', '70']);
  assert.ok(rep.options.every(o => !o.disabled));

  // Another quantity in the same unit keeps the filter typed.
  num.value = '30';
  h.elements.get('qty').value = 'TH';
  h.elements.get('qty').listeners.get('change')();
  assert.equal(label.textContent, 'min dBZ');
  assert.equal(num.value, '30');

  rep.value = 'isosurface';
  h.elements.get('qty').value = 'VRADH';
  h.elements.get('qty').listeners.get('change')();
  assert.equal(label.textContent, 'min m/s');
  assert.equal(num.value, '', 'no dBZ floor for a velocity');
  assert.equal(legendTitle.textContent, 'Radial velocity (m/s)');
  assert.deepEqual(legendTicks(h), ['-40', '-20', '0', '20', '40']);
  // The grid products are reflectivity products: the view falls back to points.
  assert.equal(rep.value, 'points');
  assert.deepEqual(rep.options.filter(o => o.disabled).map(o => o.value), ['isosurface', 'echotop', 'voxels']);

  h.elements.get('qty').value = 'RHOHV';
  h.elements.get('qty').listeners.get('change')();
  assert.equal(label.textContent, 'min value');
  assert.equal(legendTitle.textContent, 'Correlation coefficient');
  assert.deepEqual(legendTicks(h), ['0', '0.2', '0.4', '0.6', '0.8', '1']);

  h.elements.get('qty').value = 'DBZH';
  h.elements.get('qty').listeners.get('change')();
  assert.equal(num.value, '5');
  assert.ok(rep.options.every(o => !o.disabled));
});

// #385: each view's legend shows what its colours encode.
test('echo tops get the height legend, isosurfaces a swatch per shell', async t => {
  const h = harness(t, null, { search: '?collection=A&representation=isosurface&threshold=35' });
  const height = { title: 'Echo-top height', unit: 'km', min: 0, max: 15, stops: stops(0, 15) };
  const doc = { times: volumeTimes, quantities: [reflectivity], representations: ['points', 'isosurface', 'echotop', 'voxels'],
    color_axes: { echotop: { axis: 'height', legend: height } } };
  serve(h, { '/3dtiles/collections': { collections: [{ id: 'A' }] }, '/3dtiles/collections/A': doc });
  h.run('loadFrames = async () => {}');
  await h.run('loadCollections()');
  const legend = h.elements.get('legend'), rep = h.elements.get('rep'), num = h.elements.get('num');
  const title = legend.querySelector('.ltitle'), scale = legend.querySelector('.lwrap'), shells = legend.querySelector('.lshells');
  const swatches = () => shells.children.map(row => [row.children[0].style.background, row.children[1].textContent]);
  // The linked threshold, not the default list. 35 dBZ is halfway up 0–70.
  assert.equal(legend.hidden, false);
  assert.equal(title.textContent, 'Reflectivity (dBZ)');
  assert.equal(scale.hidden, true);
  assert.equal(shells.hidden, false);
  assert.deepEqual(swatches(), [['rgb(128,128,128)', 'shell at 35 dBZ']]);
  // Another list: sorted as drawn, strongest on top, repeats once, and the ends
  // of the ramp past its range.
  const commit = value => { num.value = value; num.listeners.get('change')(); };
  commit('70, 0,80,0');
  assert.deepEqual(swatches(), [['rgb(255,255,255)', 'shell at 80 dBZ'], ['rgb(255,255,255)', 'shell at 70 dBZ'], ['rgb(0,0,0)', 'shell at 0 dBZ']]);
  // Empty: the server draws its default shell.
  commit('');
  assert.deepEqual(swatches().map(s => s[1]), ['shell at 20 dBZ']);
  // A list the server refuses has no shells to explain.
  for (const bad of ['20,x', '20,', '1,2,3,4,5,6']) { commit(bad); assert.equal(legend.hidden, true, bad); }

  rep.value = 'echotop';
  rep.listeners.get('change')();
  assert.equal(legend.hidden, false);
  assert.equal(title.textContent, 'Echo-top height (km)');
  assert.equal(scale.hidden, false);
  assert.equal(shells.hidden, true);
  assert.deepEqual(legendTicks(h), ['0', '2.5', '5', '7.5', '10', '12.5', '15']);
  rep.value = 'points';
  rep.listeners.get('change')();
  assert.equal(title.textContent, 'Reflectivity (dBZ)');
  assert.equal(scale.hidden, false);

  // A server that predates `color_axes`: no legend rather than a wrong one.
  delete doc.color_axes;
  await h.run('loadCollectionMeta(true)');
  rep.value = 'echotop';
  rep.listeners.get('change')();
  assert.equal(legend.hidden, true);
});

// Quantity, view and filter first, the collection last: a narrow bar's
// ellipsis cuts the collection, which its select names.
test('the status line names the quantity, view and collection by title', async t => {
  const h = harness(t);
  h.run(`$coll.innerHTML = ''; $coll.appendChild({ value: 'A', textContent: 'Radar A' });
    $qty.innerHTML = ''; $qty.appendChild({ value: 'DBZH', textContent: 'Reflectivity' });
    $rep.innerHTML = ''; $rep.appendChild({ value: 'points', textContent: 'Point cloud' });
    $num.value = '5'; updateStatus(filterLabel());`);
  assert.equal(h.elements.get('status').textContent, 'Reflectivity · Point cloud · ≥ 5 dBZ · Radar A');
});

test('the view round-trips through the URL, and ?collection= opens a volume', async t => {
  const h = harness(t, null, { search: '?base=/3dtiles&collection=B&quantity=VRADH&representation=points&min_value=-10&datetime=2026-05-15T00%3A05%3A00Z' });
  serve(h, {
    '/3dtiles/collections': { collections: [{ id: 'A', title: 'Radar A' }, { id: 'B', title: 'Radar B' }] },
    '/3dtiles/collections/B': { times: volumeTimes, quantities: [reflectivity, velocity], representations: ['points'] },
  });
  await finishFrames(h, h.run('loadCollections()'));
  assert.equal(h.run('$coll.value'), 'B');
  assert.equal(h.run('$qty.value'), 'VRADH');
  assert.equal(h.run('$num.value'), '-10');
  assert.equal(h.run('frameTimes[frameIdx]'), '2026-05-15T00:05:00Z');
  assert.ok(h.created.every(ts => /quantity=VRADH&min_value=-10/.test(ts.url)));
  const written = new URL(h.urls.at(-1), 'https://test');
  assert.equal(written.pathname, '/3dtiles/viewer');
  assert.deepEqual(Object.fromEntries(written.searchParams), { base: '/3dtiles', collection: 'B', quantity: 'VRADH',
    representation: 'points', min_value: '-10', datetime: '2026-05-15T00:05:00Z' });
  // Dragging the slider seeks without writing the URL per step (Safari throws
  // after 100 replaceState calls in 30 s); releasing it writes the frame. The
  // latest frame is written as no time at all, so the link follows new volumes.
  const writes = h.urls.length;
  h.elements.get('time').value = '2';
  h.elements.get('time').listeners.get('input')();
  h.elements.get('time').value = '1';
  h.elements.get('time').listeners.get('input')();
  h.elements.get('time').value = '2';
  h.elements.get('time').listeners.get('input')();
  assert.equal(h.urls.length, writes);
  assert.equal(h.run('frameIdx'), 2);
  h.elements.get('time').listeners.get('change')();
  assert.equal(h.urls.length, writes + 1);
  assert.equal(new URL(h.urls.at(-1), 'https://test').searchParams.has('datetime'), false);
});
