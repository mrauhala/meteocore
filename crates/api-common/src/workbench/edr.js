// The EDR data pages' script, progressive enhancement only: the query form's
// URL and the locations filter. Loaded with `defer`, on every EDR data page.
(() => {
  // A named field shadows the form's own member of that name: a form with
  // hidden fields that echo `action` or `querySelector` answers them for
  // `form.action` and `form.querySelector`. So the form's members are taken
  // from their prototypes (#1608).
  const attribute = (el, name) => Element.prototype.getAttribute.call(el, name);
  const find = (el, selector) => Element.prototype.querySelector.call(el, selector);
  const listen = (el, type, listener) => EventTarget.prototype.addEventListener.call(el, type, listener);
  const controls = form => Object.getOwnPropertyDescriptor(HTMLFormElement.prototype, 'elements').get.call(form);

  // As the server writes a query value: `,`, `:` and `/` stay readable.
  const encode = value => encodeURIComponent(value)
    .replace(/[!'*]/g, c => '%' + c.charCodeAt(0).toString(16).toUpperCase())
    .replace(/%2C/gi, ',').replace(/%3A/gi, ':').replace(/%2F/gi, '/');

  // The parameter checkboxes as one `parameter-name`, a free time over the
  // select, empty fields left out, the URL line and its Copy button kept
  // current, and the submit navigating to that URL.
  document.querySelectorAll('form[data-edr-query]').forEach(form => {
    const preview = find(form, '[data-query-url]'), copy = find(form, '[data-query-copy]');
    const build = () => {
      const pairs = [];
      for (const el of controls(form)) {
        if (el.matches('fieldset[data-parameters]')) {
          const names = [...el.querySelectorAll('input[data-parameter]:checked')].map(c => c.value);
          if (names.length) pairs.push(['parameter-name', names.join(',')]);
          continue;
        }
        if (!el.name) continue;
        const custom = find(form, `[data-custom="${CSS.escape(el.name)}"]`);
        const value = (custom && custom.value.trim() ? custom.value : el.value).trim();
        if (value !== '') pairs.push([el.name, value]);
      }
      const url = new URL(attribute(form, 'action') || '', location.href);
      return url.origin + url.pathname + (pairs.length ? '?' + pairs.map(([k, v]) => encode(k) + '=' + encode(v)).join('&') : '');
    };
    const update = () => {
      const href = build();
      if (preview) preview.textContent = href;
      if (copy) copy.dataset.copy = href;
    };
    listen(form, 'input', update);
    listen(form, 'change', update);
    listen(form, 'submit', event => {
      if (!HTMLFormElement.prototype.reportValidity.call(form)) return;
      event.preventDefault();
      location.href = build();
    });
    update();
  });

  // The `/locations` filter: hides the rows whose id and label do not hold
  // the typed text, and says how many are shown.
  const input = document.getElementById('location-filter');
  if (input) {
    const status = document.querySelector('[data-filter-status]');
    const rows = [...document.querySelectorAll('[data-locations] tbody tr')];
    input.addEventListener('input', () => {
      const term = input.value.trim().toLowerCase();
      let shown = 0;
      rows.forEach(row => {
        const hit = !term || row.dataset.location.includes(term);
        row.hidden = !hit;
        if (hit) shown++;
      });
      status.textContent = term ? `${shown} of ${rows.length} shown` : '';
    });
  }
})();
