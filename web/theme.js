// Тема интерфейса: светлая или тёмная, выбор хранится в localStorage этого
// браузера. Скрипт подключается в <head> до стилей, чтобы страница сразу
// открылась в нужной теме и не мигала. Токены — в design-system.css.
(function(){
  const KEY = 'prisma.theme';
  function read(){
    let v = null;
    try { v = localStorage.getItem(KEY); } catch(e){}
    if (v !== 'light' && v !== 'dark') {
      v = window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'dark';
    }
    return v;
  }
  let cur = read();
  function apply(name){
    cur = name === 'light' ? 'light' : 'dark';
    document.documentElement.dataset.theme = cur;
    for (const b of document.querySelectorAll('.tswitch button')) {
      b.setAttribute('aria-pressed', String(b.dataset.theme === cur));
    }
    window.dispatchEvent(new CustomEvent('prisma-theme', { detail: cur }));
  }
  window.prismaTheme = {
    get: () => cur,
    set(name){
      try { localStorage.setItem(KEY, name); } catch(e){}
      apply(name);
    },
    // переключатель в шапке страницы: <div class="tswitch" id="..."></div>
    mount(sel){
      const box = typeof sel === 'string' ? document.querySelector(sel) : sel;
      if (!box || box.querySelector('button')) return;
      const group = document.createElement('div');
      group.className = 'tswitch';
      group.setAttribute('role', 'group');
      group.setAttribute('aria-label', 'Тема оформления');
      for (const [name, label, title] of [['light', '☀', 'Светлая тема'], ['dark', '☾', 'Тёмная тема']]) {
        const b = document.createElement('button');
        b.type = 'button';
        b.className = 'tswitch-btn';
        b.dataset.theme = name;
        b.textContent = label;
        b.title = title;
        b.setAttribute('aria-label', title);
        group.appendChild(b);
      }
      box.appendChild(group);
      box.addEventListener('click', e => {
        const b = e.target.closest('button[data-theme]');
        if (b) this.set(b.dataset.theme);
      });
      apply(cur);
    }
  };
  document.documentElement.dataset.theme = cur;

  // цвет токена текущей темы для canvas-отрисовки (значения — из :root/[data-theme])
  let cacheTheme = null, cache = {};
  window.prismaColor = function(name, alpha){
    const th = cur;
    if (cacheTheme !== th) { cacheTheme = th; cache = {}; }
    if (!(name in cache)) {
      cache[name] = getComputedStyle(document.documentElement).getPropertyValue('--' + name).trim() || '#888';
    }
    const c = cache[name];
    if (alpha === undefined || c[0] !== '#') return c;
    const n = parseInt(c.slice(1), 16);
    return `rgba(${(n >> 16) & 255},${(n >> 8) & 255},${n & 255},${alpha})`;
  };
  window.prismaFont = function(px, mono){
    const name = window.prismaColor(mono ? 'mono' : 'font').split(',')[0].trim();
    return `${px}px ${name}`;
  };
  window.addEventListener('prisma-theme', () => { cacheTheme = null; });
})();
