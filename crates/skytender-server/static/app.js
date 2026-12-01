// Expand/collapse via arrow: button.toggle[data-toggle=KEY] shows and hides all elements
// with data-toggled=KEY (error rows in "Recent runs", the "Events" section).
// Everything is collapsed by default; the state survives the htmx refresh every few
// seconds as well as page changes.
(() => {
  const open = new Set();
  const apply = (root) => {
    root.querySelectorAll('button.toggle[data-toggle]').forEach((b) => {
      const key = b.dataset.toggle;
      const isOpen = open.has(key);
      root.querySelectorAll(`[data-toggled="${key}"]`).forEach((el) => { el.hidden = !isOpen; });
      b.textContent = isOpen ? '▾' : '▸';
      b.setAttribute('aria-expanded', String(isOpen));
    });
  };
  document.addEventListener('click', (e) => {
    const b = e.target.closest('button.toggle[data-toggle]');
    if (!b) return;
    const key = b.dataset.toggle;
    if (open.has(key)) open.delete(key); else open.add(key);
    apply(document);
  });
  document.addEventListener('htmx:afterSwap', (e) => apply(e.detail.target));
})();
