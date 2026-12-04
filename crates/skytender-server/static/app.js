// Small UI helpers on top of htmx. No build step, no dependencies.
(() => {
  // ---------------------------------------------------------------- Expand/collapse
  // button.toggle[data-toggle=KEY] shows and hides all elements with data-toggled=KEY
  // (error rows in "Recent runs", the "Events" section). Collapsed by default; the state
  // survives the periodic htmx refresh and page changes.
  const open = new Set();
  const applyToggles = (root) => {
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
    applyToggles(document);
  });

  // ---------------------------------------------------------------- Toasts
  // Any .toast rendered into the page (flash messages after a redirect, htmx responses)
  // moves into the #toasts stack. Successes fade out on their own; errors stay until closed.
  const ICONS = { ok: 'check', warn: 'alert', err: 'alert' };
  const dismiss = (t) => { t.classList.add('leaving'); setTimeout(() => t.remove(), 200); };
  const adoptToasts = (root) => {
    const stack = document.getElementById('toasts');
    if (!stack) return;
    root.querySelectorAll('.toast:not([data-ready])').forEach((t) => {
      t.dataset.ready = '1';
      const kind = ['ok', 'warn', 'err'].find((k) => t.classList.contains(k)) || 'ok';
      const msg = document.createElement('div');
      msg.className = 'msg';
      msg.append(...t.childNodes);
      t.innerHTML = `<svg class="i"><use href="#i-${ICONS[kind]}"/></svg>`;
      const x = document.createElement('button');
      x.type = 'button'; x.className = 'x'; x.title = 'Dismiss';
      x.innerHTML = '<svg class="i"><use href="#i-x"/></svg>';
      x.addEventListener('click', () => dismiss(t));
      t.append(msg, x);
      if (t.classList.contains('err')) t.setAttribute('role', 'alert');
      stack.append(t);
      if (kind === 'ok') setTimeout(() => dismiss(t), 6000);
    });
  };
  // Flash messages come in via ?msg=/?err=; drop them from the URL so a reload doesn't repeat them.
  const cleanUrl = () => {
    const u = new URL(location.href);
    if (!u.searchParams.has('msg') && !u.searchParams.has('err')) return;
    u.searchParams.delete('msg'); u.searchParams.delete('err');
    history.replaceState(null, '', u.pathname + (u.search || '') + u.hash);
  };

  // ---------------------------------------------------------------- Confirm dialog
  // <form data-confirm="Message" data-confirm-title="…" data-confirm-ok="Delete"
  //       data-confirm-kind="primary"> asks in a <dialog> before it submits.
  document.addEventListener('submit', (e) => {
    const form = e.target;
    if (!(form instanceof HTMLFormElement) || !form.dataset.confirm) return;
    if (form.dataset.confirmed) { delete form.dataset.confirmed; return; }
    const dlg = document.getElementById('confirm');
    if (!dlg || !dlg.showModal) return; // very old browser: submit without asking
    e.preventDefault();
    const submitter = e.submitter;
    const primary = form.dataset.confirmKind === 'primary';
    dlg.classList.toggle('primary', primary);
    dlg.querySelector('.title').textContent = form.dataset.confirmTitle || 'Are you sure?';
    dlg.querySelector('.msg').textContent = form.dataset.confirm;
    const ok = dlg.querySelector('button.ok');
    ok.textContent = form.dataset.confirmOk || 'Confirm';
    ok.className = primary ? 'ok' : 'ok danger solid';
    dlg.returnValue = '';
    const action = form.getAttribute('action');
    dlg.addEventListener('close', () => {
      if (dlg.returnValue !== 'ok') return;
      // The periodic htmx refresh may have replaced the form while the dialog was open:
      // submit its current twin (same action) instead of the detached original.
      const target = form.isConnected ? form
        : [...document.querySelectorAll('form[data-confirm]')].find((f) => f.getAttribute('action') === action);
      if (!target) return;
      target.dataset.confirmed = '1';
      target.requestSubmit(target === form && submitter && submitter.form === form ? submitter : undefined);
    }, { once: true });
    dlg.showModal();
    dlg.querySelector('button[value=cancel]').focus();
  });

  // ---------------------------------------------------------------- Light/dark theme
  // base.html sets <html data-theme> before the first paint. The sidebar switch saves an
  // explicit choice; without one the theme follows the OS setting, also when it changes.
  const THEME_KEY = 'skytender-theme';
  const stored = () => { try { return localStorage.getItem(THEME_KEY); } catch { return null; } };
  const showTheme = () => {
    document.querySelectorAll('[data-theme-set]').forEach((b) => {
      b.setAttribute('aria-pressed', String(b.dataset.themeSet === document.documentElement.dataset.theme));
    });
  };
  document.addEventListener('click', (e) => {
    const b = e.target.closest('[data-theme-set]');
    if (!b) return;
    document.documentElement.dataset.theme = b.dataset.themeSet;
    try { localStorage.setItem(THEME_KEY, b.dataset.themeSet); } catch { /* private mode */ }
    showTheme();
  });
  matchMedia('(prefers-color-scheme: dark)').addEventListener('change', (e) => {
    if (stored()) return;
    document.documentElement.dataset.theme = e.matches ? 'dark' : 'light';
    showTheme();
  });

  // ---------------------------------------------------------------- Cron hints
  // <input data-cron="HINT-ID" data-cron-empty="Off"> keeps the element HINT-ID showing the
  // expression in plain English (or why it's invalid) while the user types. The server
  // does the parsing (/p/cron), so the hint matches what saving will accept.
  const cronTimers = new WeakMap();
  const cronSeq = new WeakMap();
  document.addEventListener('input', (e) => {
    const input = e.target;
    if (!(input instanceof HTMLInputElement) || !input.dataset.cron) return;
    const hint = document.getElementById(input.dataset.cron);
    if (!hint) return;
    clearTimeout(cronTimers.get(input));
    cronTimers.set(input, setTimeout(async () => {
      const seq = (cronSeq.get(input) || 0) + 1;
      cronSeq.set(input, seq);
      const q = new URLSearchParams({ expr: input.value, empty: input.dataset.cronEmpty || '' });
      try {
        const r = await fetch(`/p/cron?${q}`, { headers: { Accept: 'application/json' } });
        if (!r.ok) return;
        const h = await r.json();
        if (cronSeq.get(input) !== seq) return; // a newer request is under way
        hint.className = `cron-hint ${h.class}`;
        hint.textContent = h.text;
      } catch { /* offline: keep the last hint */ }
    }, 200));
  });

  // ---------------------------------------------------------------- Wiring
  const init = (root) => { applyToggles(root); adoptToasts(root); showTheme(); };
  document.addEventListener('htmx:afterSwap', (e) => init(e.detail.target));
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', () => { init(document); cleanUrl(); });
  } else { init(document); cleanUrl(); }
})();
