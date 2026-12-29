// Run with: node --test crates/api-common/tests/edr.test.cjs
// Exercise the shipped EDR data pages' script with a stub form. The stub
// shadows its members with its named controls, as a browser's form does.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const script = fs.readFileSync(`${__dirname}/../src/workbench/edr.js`, 'utf8');

class EventTarget {
  #listeners = {};
  addEventListener(type, listener) { (this.#listeners[type] ||= []).push(listener); }
  fire(type) {
    const event = { prevented: false, preventDefault() { this.prevented = true; } };
    (this.#listeners[type] || []).forEach(listener => listener(event));
    return event;
  }
}
class Element extends EventTarget {
  #attributes; #found;
  constructor(attributes = {}, found = {}) { super(); this.#attributes = attributes; this.#found = found; }
  getAttribute(name) { return this.#attributes[name] ?? null; }
  querySelector(selector) {
    // A browser throws on a selector its value breaks out of.
    if (!/^\[[a-z-]+(="(?:[^"\\]|\\.)*")?\]$/.test(selector)) throw new SyntaxError(selector);
    return this.#found[selector] || null;
  }
}
class HTMLFormElement extends Element {
  #controls;
  constructor(action, controls, found) {
    super({ action }, found);
    this.#controls = controls;
    for (const control of controls) {
      if (control.name) Object.defineProperty(this, control.name, { value: control });
    }
  }
  get elements() { return this.#controls; }
  get action() { return 'https://x' + this.getAttribute('action'); }
  reportValidity() { return true; }
}
const field = (name, value) => ({ name, value, matches: () => false });

function run(controls, custom = {}) {
  const preview = {}, copy = { dataset: {} };
  const form = new HTMLFormElement('/edr/collections/c/position', controls,
    { '[data-query-url]': preview, '[data-query-copy]': copy, ...custom });
  const location = { href: 'https://x/edr/collections/c/position?f=html' };
  vm.runInNewContext(script, {
    EventTarget, Element, HTMLFormElement, URL, location,
    CSS: { escape: text => text.replace(/[^\w-]/g, c => '\\' + c) },
    document: { querySelectorAll: () => [form], getElementById: () => null },
  });
  return { form, preview, copy, location };
}

test('the form builds its URL from its fields', () => {
  const { form, preview, copy, location } = run([field('coords', 'POINT(25 60)'), field('datetime', ''), field('f', 'HTML')],
    { '[data-custom="datetime"]': { value: '2026-06-07T00:00:00Z' } });
  const url = 'https://x/edr/collections/c/position?coords=POINT(25%2060)&datetime=2026-06-07T00:00:00Z&f=HTML';
  assert.equal(preview.textContent, url);
  assert.equal(copy.dataset.copy, url);
  assert.equal(EventTarget.prototype.fire.call(form, 'submit').prevented, true);
  assert.equal(location.href, url);
});

// #1608: the hidden fields echo the request's own parameters, whatever their
// names.
test('fields named like form members, or holding a quote, are sent as fields', () => {
  const names = ['action', 'querySelector', 'elements', 'addEventListener', 'reportValidity', 'getAttribute', 'x"]'];
  const { form, preview, location } = run([field('coords', 'POINT(25 60)'), ...names.map(name => field(name, '1'))]);
  const url = 'https://x/edr/collections/c/position?coords=POINT(25%2060)&action=1&querySelector=1&elements=1'
    + '&addEventListener=1&reportValidity=1&getAttribute=1&x%22%5D=1';
  assert.equal(preview.textContent, url);
  EventTarget.prototype.fire.call(form, 'submit');
  assert.equal(location.href, url);
});
