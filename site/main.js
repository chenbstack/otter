(() => {
  const $ = (s, r = document) => r.querySelector(s);
  const $$ = (s, r = document) => [...r.querySelectorAll(s)];
  const RM = matchMedia('(prefers-reduced-motion: reduce)').matches;

  /* 1. 亮暗主题切换（默认跟随系统） */
  const root = document.documentElement;
  const mqLight = matchMedia('(prefers-color-scheme: light)');
  const sysTheme = () => (mqLight.matches ? 'light' : 'dark');
  const savedTheme = localStorage.getItem('otter_site_theme');
  root.setAttribute('data-theme', savedTheme || sysTheme());
  mqLight.addEventListener('change', () => {
    if (!localStorage.getItem('otter_site_theme')) {
      root.setAttribute('data-theme', sysTheme());
    }
  });
  $('#themeBtn')?.addEventListener('click', () => {
    const next = root.getAttribute('data-theme') === 'light' ? 'dark' : 'light';
    root.setAttribute('data-theme', next);
    if (next === sysTheme()) {
      localStorage.removeItem('otter_site_theme');
    } else {
      localStorage.setItem('otter_site_theme', next);
    }
  });

  /* 2. 中英双语切换 */
  const qLang = new URLSearchParams(location.search).get('lang');
  let lang = qLang || localStorage.getItem('otter_site_lang') || (navigator.language.startsWith('zh') ? 'zh' : 'en');
  const i18nEls = $$('[data-en]');
  i18nEls.forEach(el => { el._zh = el.innerHTML; });
  const TITLES = {
    zh: 'Otter — 一个 SSH 连接，管好所有服务器',
    en: 'Otter — One SSH, every server under control'
  };
  function setLang(l) {
    lang = l === 'en' ? 'en' : 'zh';
    localStorage.setItem('otter_site_lang', lang);
    root.lang = lang;
    document.title = TITLES[lang];
    i18nEls.forEach(el => {
      el.innerHTML = lang === 'en' ? el.dataset.en : el._zh;
    });
    const lb = $('#langBtn');
    if (lb) lb.textContent = lang === 'en' ? '中文' : 'EN';
    updateOsHint();
  }
  $('#langBtn')?.addEventListener('click', () => setLang(lang === 'zh' ? 'en' : 'zh'));

  /* 3. 系统识别 */
  const ua = navigator.platform + ' ' + navigator.userAgent;
  const isWin = /Win/i.test(ua);
  const isMac = /Mac/i.test(ua);
  function updateOsHint() {
    const el = $('#osHint');
    if (!el) return;
    if (isMac) {
      el.textContent = lang === 'en' ? 'Detected macOS (Apple Silicon) · Also on Windows & Linux' : '已识别 macOS (Apple 芯片) · 同时支持 Windows 与 Linux';
    } else if (isWin) {
      el.textContent = lang === 'en' ? 'Detected Windows (x86_64) · Also on macOS & Linux' : '已识别 Windows (x86_64) · 同时支持 macOS 与 Linux';
    }
  }
  setLang(lang);

  /* 4. 滚动渐现 */
  const io = new IntersectionObserver(entries => {
    entries.forEach(e => {
      if (e.isIntersecting) {
        e.target.classList.add('in');
        io.unobserve(e.target);
      }
    });
  }, { threshold: 0.12 });
  $$('.rv').forEach(el => io.observe(el));

  /* 5. 功能 Showcase Tab 切换 */
  const tabsWrap = $('#showcaseTabs');
  if (tabsWrap) {
    const tabs = $$('.tab', tabsWrap);
    const panels = $$('.tab-panel', tabsWrap);
    tabs.forEach(btn => {
      btn.addEventListener('click', () => {
        const key = btn.dataset.tab;
        tabs.forEach(t => {
          const on = t === btn;
          t.classList.toggle('on', on);
          t.setAttribute('aria-selected', String(on));
        });
        panels.forEach(p => {
          const on = p.dataset.panel === key;
          p.classList.toggle('on', on);
          const v = $('video', p);
          if (v) {
            if (on) v.play().catch(() => {});
            else v.pause();
          }
        });
      });
    });
  }

  /* 6. 亮暗双主题拖动对比滑块 */
  const cmp = $('#compare');
  const cmpBox = $('.compare-box', cmp || document);
  const cmpClip = $('#cmpClip');
  const cmpHandle = $('#cmpHandle');
  if (cmpBox && cmpClip && cmpHandle) {
    let pct = 50;
    let dragging = false;
    const applyPct = p => {
      pct = Math.max(4, Math.min(96, p));
      cmpClip.style.clipPath = `inset(0 ${100 - pct}% 0 0)`;
      cmpHandle.style.left = pct + '%';
      cmpHandle.setAttribute('aria-valuenow', String(Math.round(pct)));
    };
    const fromClientX = x => {
      const r = cmpBox.getBoundingClientRect();
      applyPct(((x - r.left) / r.width) * 100);
    };
    cmpBox.addEventListener('pointerdown', e => {
      dragging = true;
      cmpBox.setPointerCapture(e.pointerId);
      fromClientX(e.clientX);
    });
    cmpBox.addEventListener('pointermove', e => {
      if (dragging) fromClientX(e.clientX);
    });
    cmpBox.addEventListener('pointerup', () => { dragging = false; });
    cmpBox.addEventListener('pointercancel', () => { dragging = false; });
    cmpHandle.addEventListener('keydown', e => {
      if (e.key === 'ArrowLeft') { e.preventDefault(); applyPct(pct - 5); }
      if (e.key === 'ArrowRight') { e.preventDefault(); applyPct(pct + 5); }
    });
  }

  /* 7. 零安装终端动画 */
  const TERM_LINES = [
    ['$ ssh root@prod-1', 'pr'],
    ['Connected via russh · 0 web panels installed.', 'ok'],
    ['$ docker ps --format "{{.Names}}"', 'pr'],
    ['otter-edge  api-gateway  ai-copilot  postgres-main  redis-cache', 'dm'],
    ['$ otter tunnel -L 127.0.0.1:5433 -> docker:postgres-main:5432', 'pr'],
    ['Resolved container IP 172.19.0.2 · forwarding ready.', 'ok'],
    ['# Everything rendered natively on your GPU.', 'dm']
  ];
  const termPre = $('#termAnim');
  if (termPre) {
    let started = false;
    async function runTerm() {
      termPre.innerHTML = '';
      for (const [text, cls] of TERM_LINES) {
        const sp = document.createElement('span');
        sp.className = cls;
        termPre.append(sp, '\n');
        if (RM) {
          sp.textContent = text;
        } else {
          for (const ch of text) {
            sp.textContent += ch;
            await new Promise(r => setTimeout(r, cls === 'pr' ? 24 : 7));
          }
          await new Promise(r => setTimeout(r, cls === 'pr' ? 180 : 280));
        }
      }
      termPre.insertAdjacentHTML('beforeend', '<span class="cur"></span>');
    }
    const tio = new IntersectionObserver(es => {
      if (es[0].isIntersecting && !started) {
        started = true;
        runTerm();
        tio.disconnect();
      }
    }, { threshold: 0.35 });
    tio.observe(termPre);
  }

  /* 8. 应用商店生态跑马灯 */
  const mq = $('#mq');
  if (mq) {
    const fill = names => {
      const html = names.map(n => `<span>${n}</span>`).join('');
      mq.innerHTML = html + html;
    };
    fetch('https://raw.githubusercontent.com/chenbstack/otter/main/apps/catalog.json')
      .then(r => r.json())
      .then(d => fill((d.apps || d).map(x => x.name)))
      .catch(() => fill(['PostgreSQL', 'MySQL', 'Redis', 'n8n', 'Open WebUI', 'Grafana', 'MinIO', 'Vaultwarden', 'Uptime Kuma', 'Syncthing', 'PocketBase', 'Meilisearch']));
  }

  /* 9. 自动拉取 GitHub 最新 Release */
  fetch('https://api.github.com/repos/chenbstack/otter/releases/latest')
    .then(r => r.ok ? r.json() : null)
    .then(rel => {
      if (!rel || !rel.tag_name) return;
      const ver = rel.tag_name;
      const assets = rel.assets || [];
      const mac = assets.find(a => /\.dmg$/i.test(a.name));
      const win = assets.find(a => /setup\.exe$/i.test(a.name) || /\.exe$/i.test(a.name));
      const lin = assets.find(a => /linux.*\.tar\.gz$/i.test(a.name));
      if (mac && $('#dlMac')) $('#dlMac').href = mac.browser_download_url;
      if (win && $('#dlWin')) $('#dlWin').href = win.browser_download_url;
      if (lin && $('#dlLin')) $('#dlLin').href = lin.browser_download_url;
      const heroDl = $('#heroDl');
      if (heroDl) {
        if (isMac && mac) heroDl.href = mac.browser_download_url;
        else if (isWin && win) heroDl.href = win.browser_download_url;
      }
      const badge = $('#verBadge');
      if (badge) {
        badge.textContent = lang === 'en'
          ? `${ver} · Rust + GPUI Native · Zero bytes installed`
          : `${ver} · Rust + GPUI 原生客户端 · 服务器零安装`;
      }
      const vl = $('#verLine');
      if (vl) {
        vl.textContent = lang === 'en'
          ? `Latest release ${ver} · Free and open source on GitHub.`
          : `最新版本 ${ver} · 免费开源，支持应用内一键自动更新。`;
      }
    })
    .catch(() => {});
})();
