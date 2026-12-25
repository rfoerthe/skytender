// Small UI helpers on top of htmx. No build step, no dependencies.
(() => {
  // ---------------------------------------------------------------- Expand/collapse
  // button.toggle[data-toggle=KEY] shows and hides all elements with data-toggled=KEY
  // (error rows in "Recent runs", "Maintenance & Snapshots", the "Events" column). Closed by
  // default, open with data-toggle-default="open". The state survives the periodic htmx
  // refresh and page changes; with data-toggle-persist it is also saved in the browser
  // (node.html applies the saved state before the first paint). An element that opens gets
  // a "toggle-open" event (the "Events" column reloads on it).
  const SECTIONS_KEY = 'skytender-sections';
  const state = new Map();
  try {
    const saved = JSON.parse(localStorage.getItem(SECTIONS_KEY)) || {};
    for (const [k, v] of Object.entries(saved)) state.set(k, !!v);
  } catch { /* private mode or bad JSON: defaults */ }
  const isOpen = (b) => state.has(b.dataset.toggle) ? state.get(b.dataset.toggle) : b.dataset.toggleDefault === 'open';
  const applyToggles = (root) => {
    root.querySelectorAll('button.toggle[data-toggle]').forEach((b) => {
      const open = isOpen(b);
      document.querySelectorAll(`[data-toggled="${b.dataset.toggle}"]`).forEach((el) => {
        const opened = el.hidden && open;
        el.hidden = !open;
        if (opened) el.dispatchEvent(new Event('toggle-open'));
      });
      b.setAttribute('aria-expanded', String(open));
    });
  };
  document.addEventListener('click', (e) => {
    // The whole heading of a collapsible section (and the collapsed "Events" rail) toggles too.
    const b = e.target.closest('button.toggle[data-toggle]')
      || (!e.target.closest('a, button, input, select, label') && e.target.closest('h2')?.querySelector(':scope > button.toggle.section'));
    if (!b) return;
    state.set(b.dataset.toggle, !isOpen(b));
    if (b.hasAttribute('data-toggle-persist')) {
      try {
        const saved = JSON.parse(localStorage.getItem(SECTIONS_KEY)) || {};
        saved[b.dataset.toggle] = state.get(b.dataset.toggle);
        localStorage.setItem(SECTIONS_KEY, JSON.stringify(saved));
      } catch { /* private mode: this page only */ }
    }
    applyToggles(document);
  });

  // ---------------------------------------------------------------- Toasts
  // Any .toast rendered into the page (flash messages after a redirect, htmx responses)
  // moves into the #toasts stack. Successes fade out on their own; errors, and
  // messages with a link, stay until closed.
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
      if (kind === 'ok' && !msg.querySelector('a')) setTimeout(() => dismiss(t), 6000);
    });
  };
  // Flash messages come in via ?msg=/?err=; drop them from the URL so a reload doesn't repeat them.
  const cleanUrl = () => {
    const u = new URL(location.href);
    if (!u.searchParams.has('msg') && !u.searchParams.has('err')) return;
    ['msg', 'err', 'kept'].forEach((k) => u.searchParams.delete(k));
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

  // ---------------------------------------------------------------- restic command dialog
  // button[data-restic-ls=URL] in the plans table opens dialog#restic-ls with the restic
  // command the server builds for the plan (with the repo password, so it's only fetched on
  // click and never cached). The dialog shows it masked; "Show password" reveals it, "Copy"
  // always copies the real one. Closing the dialog forgets it.
  let cmd = null; // { command, masked } of the open dialog
  let cmdSeq = 0;
  const cmdDialog = () => document.getElementById('restic-ls');
  const cmdShow = (dlg) => {
    const reveal = dlg.querySelector('[data-cmd-reveal]');
    dlg.querySelector('pre.cmd code').textContent = cmd ? (reveal.checked ? cmd.command : cmd.masked) : '';
    dlg.querySelector('pre.cmd').hidden = !cmd;
    reveal.disabled = !cmd;
    dlg.querySelector('[data-cmd-copy]').disabled = !cmd;
  };
  const cmdMsg = (dlg, text, err) => {
    const p = dlg.querySelector('.cmd-msg');
    p.textContent = text;
    p.classList.toggle('err', !!err);
  };
  document.addEventListener('click', async (e) => {
    const b = e.target.closest('[data-restic-ls]');
    const dlg = cmdDialog();
    if (!b || !dlg || !dlg.showModal) return;
    const seq = ++cmdSeq;
    cmd = null;
    dlg.querySelector('.plan').textContent = b.dataset.plan;
    dlg.querySelector('[data-cmd-reveal]').checked = false;
    cmdShow(dlg);
    cmdMsg(dlg, 'Loading…');
    dlg.showModal();
    dlg.querySelector('button[value=close]').focus();
    try {
      const r = await fetch(b.dataset.resticLs, { headers: { Accept: 'application/json' }, cache: 'no-store' });
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      const j = await r.json();
      if (seq !== cmdSeq || !dlg.open) return;
      if (j.error) { cmdMsg(dlg, j.error, true); return; }
      cmd = { command: j.command, masked: j.masked };
      cmdMsg(dlg, '');
      cmdShow(dlg);
      dlg.querySelector('[data-cmd-copy]').focus();
    } catch (err) {
      if (seq === cmdSeq) cmdMsg(dlg, `Could not load the command (${err.message}).`, true);
    }
  });
  document.addEventListener('change', (e) => {
    if (e.target.matches?.('[data-cmd-reveal]')) cmdShow(cmdDialog());
  });
  document.addEventListener('click', async (e) => {
    const b = e.target.closest('[data-cmd-copy]');
    if (!b || !cmd) return;
    const dlg = cmdDialog();
    const copied = () => {
      cmdMsg(dlg, 'Copied – the clipboard now holds the repo password.');
      b.querySelector('span').textContent = 'Copied';
      setTimeout(() => { b.querySelector('span').textContent = 'Copy'; }, 2000);
    };
    try {
      await navigator.clipboard.writeText(cmd.command);
      copied();
    } catch {
      // No clipboard API (or not allowed): copy the selected command the old way, and if
      // that fails too, leave it shown and selected for ⌘C / Ctrl+C.
      dlg.querySelector('[data-cmd-reveal]').checked = true;
      cmdShow(dlg);
      getSelection().selectAllChildren(dlg.querySelector('pre.cmd code'));
      let ok = false;
      try { ok = document.execCommand('copy'); } catch { /* not supported */ }
      if (ok) copied();
      else cmdMsg(dlg, 'The browser didn\'t allow copying – the command is selected, press ⌘C / Ctrl+C.', true);
    }
  });
  document.addEventListener('close', (e) => {
    if (e.target.id !== 'restic-ls') return;
    cmd = null;
    cmdSeq++;
    cmdShow(e.target);
    cmdMsg(e.target, '');
  }, true);

  // ---------------------------------------------------------------- Delete plan dialog
  // button[data-plan-delete=URL] in the plans table (and, for the backups of plans that are
  // gone, on the snapshots page) loads the form from URL into
  // dialog#plan-delete. The form itself is plain htmx: it fetches what it says about the
  // backups and posts to the server, which answers with an error text or a redirect.
  // Closing the dialog empties it (typed password included).
  const showPlanDelete = (dlg) => {
    if (dlg.open) return;
    dlg.showModal();
    dlg.querySelector('[data-dialog-close]')?.focus();
  };
  document.addEventListener('click', async (e) => {
    const b = e.target.closest('[data-plan-delete]');
    const dlg = document.getElementById('plan-delete');
    if (b && dlg?.showModal) {
      await htmx.ajax('GET', b.dataset.planDelete, { source: dlg, target: dlg, swap: 'innerHTML' });
      if (dlg.querySelector('form')) showPlanDelete(dlg);
    }
    e.target.closest('[data-dialog-close]')?.closest('dialog').close();
  });
  document.addEventListener('change', (e) => {
    if (!e.target.matches?.('#plan-delete input[name=backups]')) return;
    const dlg = e.target.closest('dialog');
    dlg.querySelector('.del-err').textContent = '';
    if (e.target.value === 'delete') dlg.querySelector('input[name=password]').focus();
  });
  document.addEventListener('close', (e) => {
    if (e.target.id === 'plan-delete') e.target.replaceChildren();
  }, true);

  // ---------------------------------------------------------------- Central rclone.conf
  // <form data-rclone-conf="URL"> holds one <textarea> that shows the rclone.conf with its
  // secrets masked, read-only. Its Edit switch [data-conf-edit] loads the plain text from
  // URL (JSON {text, error}) into the same field and makes it editable; switching it off
  // puts the masked text back and drops the plain text again.
  const confPlain = new WeakMap(); // form → plain text as loaded (to spot unsaved edits)
  const confState = (form, text, err) => {
    const s = form.querySelector('[data-conf-state]');
    s.textContent = text;
    s.classList.toggle('err', !!err);
  };
  const confView = (form) => {
    const ta = form.elements.content;
    ta.value = ta.defaultValue;
    ta.readOnly = true;
    confPlain.delete(form);
    form.querySelector('.conf-actions').hidden = true;
    form.querySelector('input[type=file]').value = '';
    form.querySelector('[data-conf-edit]').checked = false;
    confState(form, 'Contents – tokens and passwords hidden');
  };
  document.addEventListener('change', async (e) => {
    const sw = e.target;
    if (!sw.matches?.('[data-conf-edit]')) return;
    const form = sw.closest('form[data-rclone-conf]');
    const ta = form.elements.content;
    if (!sw.checked) {
      if (confPlain.has(form) && ta.value !== confPlain.get(form)
          && !confirm('Discard your changes to the rclone.conf?')) { sw.checked = true; return; }
      confView(form);
      return;
    }
    sw.disabled = true;
    confState(form, 'Loading…');
    try {
      const r = await fetch(form.dataset.rcloneConf, { headers: { Accept: 'application/json' }, cache: 'no-store' });
      if (!r.ok) throw new Error(`HTTP ${r.status}`);
      const j = await r.json();
      if (!sw.checked) return;
      if (j.error) throw new Error(j.error);
      confPlain.set(form, j.text);
      ta.value = j.text;
      ta.readOnly = false;
      form.querySelector('.conf-actions').hidden = false;
      confState(form, 'Editing in plain text – saving replaces the central rclone.conf on all nodes');
      ta.focus();
      ta.setSelectionRange(0, 0);
      ta.scrollTop = 0;
    } catch (err) {
      confView(form);
      confState(form, `Could not load the rclone.conf for editing (${err.message}).`, true);
    } finally {
      sw.disabled = false;
    }
  });
  // Back/forward cache: never come back to a page that still shows the plain text.
  addEventListener('pageshow', (e) => {
    if (e.persisted) document.querySelectorAll('form[data-rclone-conf]').forEach(confView);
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

  // ---------------------------------------------------------------- Select details
  // <select data-select-detail aria-describedby="ID">: of the elements [data-option] inside
  // ID, only the one for the selected option is shown (the plan form's source paths and
  // target repository).
  document.addEventListener('change', (e) => {
    const sel = e.target;
    if (!(sel instanceof HTMLSelectElement) || !sel.hasAttribute('data-select-detail')) return;
    const box = document.getElementById(sel.getAttribute('aria-describedby'));
    box?.querySelectorAll('[data-option]').forEach((el) => { el.hidden = el.dataset.option !== sel.value; });
  });

  // ---------------------------------------------------------------- Restore destination
  // The browse form's "custom destination" radio and its path field <input data-restore-dest>
  // stay in step: typing a path selects "custom", picking "default" empties the field (the
  // server treats any typed path as the destination), picking "custom" focuses it.
  document.addEventListener('input', (e) => {
    if (!e.target.matches?.('[data-restore-dest]')) return;
    const custom = e.target.form?.querySelector('input[name="dest_mode"][value="custom"]');
    if (custom && e.target.value.trim()) custom.checked = true;
  });
  document.addEventListener('change', (e) => {
    const r = e.target;
    if (!(r instanceof HTMLInputElement) || r.name !== 'dest_mode') return;
    const dest = r.form?.querySelector('[data-restore-dest]');
    if (!dest) return;
    if (r.value === 'custom') dest.focus();
    else dest.value = '';
  });

  // ---------------------------------------------------------------- Repo URL preview
  // The target form's <p data-repo-url> shows the restic repository a node gets
  // (rclone:<remote>:<base path>/<node ID>) once name, remote and base path are all filled
  // in. Same normalization as TargetForm::repo_url on the server.
  document.addEventListener('input', (e) => {
    const form = e.target.form;
    const out = form && form.querySelector('[data-repo-url]');
    if (!out || !['name', 'remote', 'base_path'].includes(e.target.name)) return;
    const v = (n) => (form.elements[n]?.value || '').trim();
    const remote = v('remote').replace(/:+$/, '');
    const base = form.elements.base_path;
    if (e.target.name === 'remote' && base?.dataset.localPlaceholder) {
      base.placeholder = remote === ':local' ? base.dataset.localPlaceholder : base.dataset.remotePlaceholder;
    }
    const path = v('base_path');
    out.hidden = !(v('name') && remote && path);
    if (!out.hidden) out.querySelector('code').textContent = `rclone:${remote}:${path.replace(/\/+$/, '')}/<node ID>`;
  });

  // ---------------------------------------------------------------- Run filter
  // "Recent runs" keeps its view state in form#runs-filter (the 5 s refresh leaves it alone,
  // see below) plus #runs-page. Links with data-runs-set="plan=x&status=ok" change the
  // filter in place; data-runs-reset clears it first, except the display preferences page size
  // and "Show unchanged". Their href is the same view as a plain page load. The address bar follows the filter, so a reload or a
  // bookmark shows the same runs.
  const RUNS_DEFAULTS = { per_page: '10' };
  const runsForm = () => document.getElementById('runs-filter');
  const setControl = (form, name, value) => {
    const el = form.elements.namedItem(name);
    if (!el) return;
    if (el instanceof HTMLSelectElement && ![...el.options].some((o) => o.value === value)) {
      el.add(new Option(value, value)); // e.g. a plan that hasn't run yet
    }
    if (el instanceof HTMLInputElement && el.type === 'checkbox') el.checked = value === el.value;
    else el.value = value; // inputs, selects and radio groups (RadioNodeList)
  };
  // "Show unchanged" is ticked by default and then sends nothing; unticked, its hidden twin
  // sends unchanged=0. Updated on "input", before the filter form's delayed request goes out.
  document.addEventListener('input', (e) => {
    if (!e.target.matches?.('[data-runs-unchanged]')) return;
    const hidden = e.target.form?.elements.namedItem('unchanged');
    if (hidden) hidden.value = e.target.checked ? '' : '0';
  }, true);
  document.addEventListener('click', (e) => {
    const a = e.target.closest('[data-runs-set]');
    const form = runsForm();
    if (!a || !form || e.metaKey || e.ctrlKey || e.shiftKey) return;
    e.preventDefault();
    if (a.hasAttribute('data-runs-reset')) {
      for (const el of form.elements) {
        if (!el.name || el.name === 'per_page' || el.name === 'unchanged') continue;
        if (el.type === 'radio') el.checked = el.value === '';
        else if (el.type === 'checkbox') el.checked = false;
        else el.value = '';
      }
    }
    for (const [k, v] of new URLSearchParams(a.dataset.runsSet)) setControl(form, k, v);
    form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
    const runs = document.getElementById('runs');
    if (runs && runs.getBoundingClientRect().top < 0) runs.scrollIntoView({ behavior: 'smooth' });
  });
  // hx-preserve keeps the filter bar by taking it out of the page and putting it back into
  // the new content, and browsers close an open <select> list when that happens – every 5 s
  // with the periodic refresh. So swaps into #node-body leave the filter bar where it is and
  // replace everything around it instead: its siblings, its parent's siblings and so on up
  // to #node-body. hx-preserve stays as the fallback when the new content has no filter bar
  // or it sits elsewhere.
  const swapAround = (target, keep, fresh, root) => {
    const levels = [];
    for (let o = keep, n = fresh; o !== target; o = o.parentNode, n = n.parentNode) {
      const op = o.parentNode;
      const np = n.parentNode;
      if (!op || !np || (op === target) !== (np === root)) return false;
      if (op !== target && (op.tagName !== np.tagName || op.id !== np.id)) return false;
      levels.push([o, n]);
    }
    const added = [];
    for (const [o, n] of levels) {
      const before = [];
      const after = [];
      for (let s = n.previousSibling; s; s = s.previousSibling) before.unshift(s);
      for (let s = n.nextSibling; s; s = s.nextSibling) after.push(s);
      while (o.previousSibling) o.previousSibling.remove();
      while (o.nextSibling) o.nextSibling.remove();
      o.before(...before);
      o.after(...after);
      added.push(...before, ...after);
      const op = o.parentNode;
      const np = n.parentNode;
      if (op === target) continue;
      for (const a of [...op.attributes]) if (!np.hasAttribute(a.name)) op.removeAttribute(a.name);
      for (const a of np.attributes) op.setAttribute(a.name, a.value);
    }
    for (const el of added) if (el.nodeType === Node.ELEMENT_NODE) htmx.process(el);
    return true;
  };
  document.addEventListener('htmx:beforeSwap', (e) => {
    const target = e.detail.target;
    if (target.id !== 'node-body' || !e.detail.shouldSwap) return;
    const keep = target.querySelector('#runs-filter');
    if (!keep) return;
    const tpl = document.createElement('template');
    tpl.innerHTML = e.detail.serverResponse;
    const fresh = tpl.content.getElementById('runs-filter');
    if (!fresh || !swapAround(target, keep, fresh, tpl.content)) return;
    e.detail.shouldSwap = false;
    init(target);
  });
  const syncRunsUrl = () => {
    const form = runsForm();
    if (!form) return;
    const q = new URLSearchParams();
    for (const [k, v] of new FormData(form)) if (v !== '' && RUNS_DEFAULTS[k] !== v) q.append(k, v);
    const page = document.getElementById('runs-page');
    if (page && page.value !== '1') q.set('runs_page', page.value);
    const search = q.toString() ? `?${q}` : '';
    if (location.search !== search) history.replaceState(null, '', location.pathname + search + location.hash);
  };

  // ---------------------------------------------------------------- Events column
  // ul#node-events[data-events-url] on the node page. The server renders the newest page;
  // every 5 s (while open and the tab is visible) the events newer than the top one go on
  // top, so older pages loaded with "Load older" stay. "Runs" (#events-runs, unticked on
  // every page load) includes run starts and ends and reloads the list. Each request carries a
  // generation number: an answer for an outdated list (Runs switched meanwhile) is dropped.
  const evList = () => document.getElementById('node-events');
  const evRuns = () => document.getElementById('events-runs')?.checked ? '1' : '';
  let evGen = 0;
  let evBusy = false;
  const evFetch = async (params) => {
    const ul = evList();
    const q = new URLSearchParams({ ...params, runs: evRuns() });
    const r = await fetch(`${ul.dataset.eventsUrl}?${q}`, { headers: { 'HX-Request': 'true' } });
    if (!r.ok) throw new Error(`HTTP ${r.status}`);
    return r.text();
  };
  const evReload = async () => {
    const ul = evList();
    if (!ul) return;
    const gen = ++evGen;
    try {
      const html = await evFetch({});
      if (gen === evGen) { ul.innerHTML = html; ul.scrollTop = 0; }
    } catch { /* offline: keep what's there */ }
  };
  const evRefresh = async () => {
    const ul = evList();
    if (!ul || ul.hidden || evBusy || document.hidden) return;
    const top = ul.querySelector('li[data-seq]');
    if (!top) { evReload(); return; } // nothing listed yet: the first page, with "Load older"
    const gen = evGen;
    evBusy = true;
    try {
      const html = (await evFetch({ after: top.dataset.seq })).trim();
      if (gen !== evGen || !html || !top.isConnected) return;
      // Keep what the reader is looking at in place if they scrolled down the list.
      const below = ul.scrollTop > 0 ? ul.scrollHeight - ul.scrollTop : null;
      ul.insertAdjacentHTML('afterbegin', html);
      if (below !== null) ul.scrollTop = ul.scrollHeight - below;
    } catch { /* offline: try again next time */ } finally { evBusy = false; }
  };
  setInterval(evRefresh, 5000);
  // In the wide layout (.events-box sticky) the box ends at the bottom of the window or of
  // its column, whichever comes first, also before the page is scrolled.
  let fitQueued = false;
  const fitEvents = () => {
    fitQueued = false;
    const box = document.querySelector('.events-box');
    if (!box) return;
    if (getComputedStyle(box).position !== 'sticky') { box.style.maxHeight = ''; return; }
    const col = box.parentElement.getBoundingClientRect();
    const top = Math.max(box.getBoundingClientRect().top, 0);
    box.style.maxHeight = `${Math.max(Math.min(innerHeight, col.bottom) - top, 160)}px`;
  };
  const queueFit = () => { if (!fitQueued) { fitQueued = true; requestAnimationFrame(fitEvents); } };
  addEventListener('scroll', queueFit, { passive: true });
  addEventListener('resize', queueFit);
  document.addEventListener('visibilitychange', evRefresh);
  document.addEventListener('toggle-open', (e) => { if (e.target === evList()) evRefresh(); }, true);
  document.addEventListener('click', async (e) => {
    const b = e.target.closest('[data-events-older]');
    if (!b) return;
    const li = b.closest('li');
    const gen = evGen;
    b.disabled = true;
    try {
      const html = await evFetch({ before: b.dataset.eventsOlder });
      if (gen === evGen && li.isConnected) li.outerHTML = html;
    } catch { b.disabled = false; }
  });
  document.addEventListener('change', (e) => { if (e.target.id === 'events-runs') evReload(); });
  const initEvents = () => {
    const cols = document.querySelector('.node-cols');
    if (cols && window.ResizeObserver) new ResizeObserver(queueFit).observe(cols);
    queueFit();
    const box = document.getElementById('events-runs');
    if (box) box.checked = false; // some browsers restore form state on reload; the list has no runs
  };

  // ---------------------------------------------------------------- Loading indicator
  // <a data-loading="Opening snapshot 9f3c2a71…"> and <form data-loading="…"> lead to pages the
  // server builds by asking the agent first (restic lists snapshots or a folder), which can
  // take a while on slow storage. On a plain click (or submit) a progress bar runs along the
  // top; after 0.4 s the page dims and a card shows the text, the time elapsed and "Cancel"
  // (stops loading). restic reports no progress, so the bar is indeterminate.
  // Safari stops drawing the page once a navigation has started, so the indicator is drawn
  // first and the navigation starts after that; and everything that moves is a CSS animation
  // of transform/opacity (the 0.4 s delay too), which Safari keeps running on the GPU. Only
  // the elapsed time needs script; it may stand still there. "Back" (bfcache) clears it.
  let loading = null;
  const stopLoading = () => {
    if (!loading) return;
    clearInterval(loading.tick);
    loading.el.remove();
    loading = null;
  };
  const startLoading = (text) => {
    stopLoading();
    const el = document.createElement('div');
    el.className = 'loading';
    el.innerHTML = '<div class="loading-dim"></div><div class="loading-bar"></div>'
      + '<div class="loading-card" role="status" aria-live="polite">'
      + '<span class="spinner" aria-hidden="true"></span><div class="msg"><strong></strong><span class="sub"></span></div>'
      + '<button type="button" class="small ghost">Cancel</button></div>';
    el.querySelector('strong').textContent = text;
    const sub = el.querySelector('.sub');
    sub.textContent = 'Asking the node…';
    const started = Date.now();
    el.querySelector('button').addEventListener('click', () => { window.stop(); stopLoading(); });
    document.body.append(el);
    loading = {
      el,
      tick: setInterval(() => {
        const s = Math.round((Date.now() - started) / 1000);
        if (s >= 5) sub.textContent = `${s} s – restic is reading the repository; on slow storage this can take a minute.`;
      }, 1000),
    };
  };
  // Two animation frames: the indicator has been drawn once before the navigation starts.
  const afterPaint = (fn) => requestAnimationFrame(() => requestAnimationFrame(fn));
  document.addEventListener('click', (e) => {
    const a = e.target.closest('a[data-loading]');
    if (!a || e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    if (a.target && a.target !== '_self') return;
    e.preventDefault();
    startLoading(a.dataset.loading);
    afterPaint(() => location.assign(a.href));
  });
  // Runs after the confirm dialog's own submit handler (registered earlier), which cancels
  // the first submit while it asks. form.submit() sends the form without another submit event.
  document.addEventListener('submit', (e) => {
    const f = e.target;
    if (!(f instanceof HTMLFormElement) || !f.dataset.loading || e.defaultPrevented) return;
    e.preventDefault();
    startLoading(f.dataset.loading);
    afterPaint(() => HTMLFormElement.prototype.submit.call(f));
  });
  addEventListener('pageshow', (e) => { if (e.persisted) stopLoading(); });

  // ---------------------------------------------------------------- Dashboard
  // Only keep user choices between htmx refreshes. If no node was chosen, the server
  // picks the one needing attention. Links in the table still open the full node page.
  let inspected = null;
  let filterSelection = null;
  // Browsers without moveBefore() lose focus when htmx reattaches the preserved field.
  document.addEventListener('htmx:beforeSwap', (e) => {
    if (e.detail.target?.id !== 'dashboard') return;
    const field = document.activeElement;
    filterSelection = field?.id === 'node-filter' ? [field.selectionStart, field.selectionEnd] : null;
  });
  const refreshState = (label, style) => {
    const badge = document.getElementById('refresh-state');
    badge.hidden = false;
    badge.className = 'dot ' + style;
    badge.textContent = label;
    badge.title = {
      Live: 'Dashboard refreshes every 10 seconds',
      Paused: 'Updates paused while entering a pairing code',
      'Update failed': 'The dashboard will retry automatically',
    }[label];
  };
  const initDashboard = (root) => {
    const dashboard = document.getElementById('dashboard');
    if (!dashboard || (root !== document && root !== dashboard)) return;
    refreshState('Live', 'ok');
    document.getElementById('updated').textContent = 'Updated at ' + new Date().toLocaleTimeString();
    const search = dashboard.querySelector('#node-filter');
    if (!search) {
      inspected = null;
      return;
    }
    const rows = [...dashboard.querySelectorAll('[data-node]')];
    const panels = [...dashboard.querySelectorAll('[data-details]')];
    const byId = new Map(rows.map(row => [row.dataset.node, row]));
    const alerts = [...dashboard.querySelectorAll('[data-alert-node]')].filter(a => byId.has(a.dataset.alertNode));
    for (const alert of alerts) byId.get(alert.dataset.alertNode).querySelector('.row-alert').removeAttribute('hidden');
    const fallback = rows.find(row => row.querySelector('.inspect').getAttribute('aria-pressed') === 'true');
    if (!byId.has(inspected)) inspected = null;

    const show = (row) => {
      const current = row.dataset.node;
      for (const r of rows) r.querySelector('.inspect').setAttribute('aria-pressed', String(r === row));
      for (const panel of panels) panel.hidden = panel.dataset.details !== current;
      const details = document.getElementById('details-' + current);
      for (const alert of alerts) {
        const node = alert.dataset.alertNode;
        if (node === current) details.querySelector('.node-alerts').append(alert);
        else dashboard.querySelector('#other-alerts').append(alert);
      }
      return details;
    };
    const filter = () => {
      const term = search.value.trim().toLowerCase();
      for (const row of rows) row.hidden = !row.dataset.search.toLowerCase().includes(term);
      const first = rows.find(row => !row.hidden);
      dashboard.querySelector('#no-matches').hidden = !!first;
      const preferred = byId.get(inspected) || fallback || rows[0];
      show(preferred.hidden && first ? first : preferred);
    };
    search.parentElement.hidden = false;
    if (filterSelection && document.activeElement !== search) {
      search.focus({ preventScroll: true });
      search.setSelectionRange(...filterSelection);
    }
    // hx-preserve keeps the input, but the rows are new.
    search.oninput = filter;
    filter();

    dashboard.querySelector('.nodes').addEventListener('click', (e) => {
      const row = e.target.closest('[data-node]');
      if (!row || e.target.closest('a')) return;
      inspected = row.dataset.node;
      const details = show(row);
      if (matchMedia('(max-width: 1100px)').matches) {
        details.focus({ preventScroll: true });
        details.scrollIntoView({ block: 'start' });
      }
    });
  };

  // ---------------------------------------------------------------- Hold refresh while editing
  // A periodic refresh (hx-trigger="every …") of an element with data-hold-while-editing
  // replaces its content, which would wipe a text field the user is filling in (the pairing
  // code under "Awaiting approval" on the dashboard): the empty, required field then blocks
  // the submit without any visible error. So the refresh is skipped while a text field inside
  // has focus or holds text, and resumes once it is empty and left.
  const EDITABLE = 'input:not([type]), input[type=text], input[type=search]:not(#node-filter), input[type=password], textarea';
  const editing = (root) => [...root.querySelectorAll(EDITABLE)]
    .some((el) => el === document.activeElement || el.value.trim() !== '');
  const holdRefresh = (e) => {
    const el = e.detail.elt;
    if (!el?.hasAttribute?.('data-hold-while-editing') || !editing(el)) return;
    e.preventDefault();
    if (el.id === 'dashboard') refreshState('Paused', 'warn');
  };
  document.addEventListener('htmx:beforeRequest', holdRefresh);
  // A user could also have started typing while the response was in flight.
  document.addEventListener('htmx:beforeSwap', holdRefresh);
  document.addEventListener('htmx:afterRequest', (e) => {
    if (e.detail.elt?.id === 'dashboard' && e.detail.failed) refreshState('Update failed', 'err');
  });

  // ---------------------------------------------------------------- Wiring
  const init = (root) => { applyToggles(root); adoptToasts(root); showTheme(); syncRunsUrl(); initDashboard(root); };
  document.addEventListener('htmx:afterSwap', (e) => init(e.detail.target));
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', () => { init(document); cleanUrl(); initEvents(); });
  } else { init(document); cleanUrl(); initEvents(); }
})();
