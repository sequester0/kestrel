const THEME_KEY = 'kestrel-theme';

type Theme = 'dark' | 'light';

function currentTheme(): Theme {
  return document.documentElement.dataset.theme === 'light' ? 'light' : 'dark';
}

function updateThemeControls(theme: Theme): void {
  const label = theme === 'dark' ? 'Switch to light theme' : 'Switch to dark theme';
  document.querySelectorAll<HTMLButtonElement>('[data-theme-toggle]').forEach((button) => {
    button.setAttribute('aria-label', label);
    button.setAttribute('title', label);
    button.setAttribute('aria-pressed', theme === 'light' ? 'true' : 'false');
  });

  const meta = document.getElementById('theme-color-meta');
  if (meta) {
    meta.setAttribute('content', theme === 'dark' ? '#0A0D14' : '#F3F5F8');
  }
}

function applyTheme(theme: Theme, persist: boolean): void {
  document.documentElement.dataset.theme = theme;
  document.documentElement.style.colorScheme = theme;
  if (persist) {
    try {
      localStorage.setItem(THEME_KEY, theme);
    } catch {
      /* storage may be unavailable in private mode */
    }
  }
  updateThemeControls(theme);
}

function initThemeToggle(): void {
  updateThemeControls(currentTheme());

  document.querySelectorAll<HTMLButtonElement>('[data-theme-toggle]').forEach((button) => {
    button.addEventListener('click', () => {
      applyTheme(currentTheme() === 'dark' ? 'light' : 'dark', true);
    });
  });

  const media = window.matchMedia('(prefers-color-scheme: light)');
  media.addEventListener('change', (event) => {
    let stored: string | null = null;
    try {
      stored = localStorage.getItem(THEME_KEY);
    } catch {
      /* ignore */
    }
    if (stored !== 'light' && stored !== 'dark') {
      applyTheme(event.matches ? 'light' : 'dark', false);
    }
  });
}

function initMobileMenu(): void {
  const toggle = document.querySelector<HTMLButtonElement>('[data-menu-toggle]');
  const menu = document.querySelector<HTMLElement>('[data-mobile-menu]');
  if (!toggle || !menu) return;

  const setOpen = (open: boolean): void => {
    toggle.setAttribute('aria-expanded', open ? 'true' : 'false');
    menu.hidden = !open;
    toggle.classList.toggle('is-open', open);
  };

  toggle.addEventListener('click', () => {
    setOpen(menu.hidden);
  });

  menu.querySelectorAll('a').forEach((link) => {
    link.addEventListener('click', () => setOpen(false));
  });

  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && !menu.hidden) {
      setOpen(false);
      toggle.focus();
    }
  });

  window.addEventListener('resize', () => {
    if (window.innerWidth >= 1024) setOpen(false);
  });
}

async function copyText(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    /* fall through to legacy path */
  }

  try {
    const area = document.createElement('textarea');
    area.value = text;
    area.setAttribute('readonly', '');
    area.style.position = 'fixed';
    area.style.opacity = '0';
    document.body.appendChild(area);
    area.select();
    const legacyDocument = document as unknown as { execCommand?: (commandId: string) => boolean };
    const copied = legacyDocument.execCommand?.('copy') ?? false;
    document.body.removeChild(area);
    return copied;
  } catch {
    return false;
  }
}

function initCopyButtons(): void {
  document.querySelectorAll<HTMLButtonElement>('[data-copy-command]').forEach((button) => {
    const text = button.dataset.copyText ?? '';
    const label = button.querySelector<HTMLElement>('[data-copy-label]');
    const idleLabel = label?.textContent ?? 'Copy';
    const idleIcon = button.querySelector<HTMLElement>('[data-copy-idle]');
    const doneIcon = button.querySelector<HTMLElement>('[data-copy-done]');
    const targetSelector = button.dataset.copyTarget;
    const target = targetSelector ? document.querySelector<HTMLElement>(targetSelector) : null;
    let timer: number | undefined;

    button.addEventListener('click', async () => {
      const ok = await copyText(text);
      if (!ok) {
        if (target) {
          try {
            const range = document.createRange();
            range.selectNodeContents(target);
            const selection = window.getSelection();
            selection?.removeAllRanges();
            selection?.addRange(range);
          } catch {
            /* selection is best-effort */
          }
        }
        if (label) label.textContent = 'Press Ctrl+C';
        window.clearTimeout(timer);
        timer = window.setTimeout(() => {
          if (label) label.textContent = idleLabel;
        }, 2600);
        return;
      }
      if (label) label.textContent = 'Copied';
      button.classList.add('is-copied');
      button.dataset.copied = 'true';
      if (idleIcon) idleIcon.classList.add('hidden');
      if (doneIcon) doneIcon.classList.remove('hidden');
      window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        if (label) label.textContent = idleLabel;
        button.classList.remove('is-copied');
        delete button.dataset.copied;
        if (idleIcon) idleIcon.classList.remove('hidden');
        if (doneIcon) doneIcon.classList.add('hidden');
      }, 1700);
    });
  });
}

function initFooterYear(): void {
  const year = String(new Date().getFullYear());
  document.querySelectorAll<HTMLElement>('[data-current-year]').forEach((el) => {
    el.textContent = year;
  });
}

function initNavbarScroll(): void {
  const nav = document.querySelector<HTMLElement>('[data-site-nav]');
  if (!nav) return;

  const threshold = 12;
  const sync = (): void => {
    nav.classList.toggle('is-scrolled', window.scrollY > threshold);
  };

  sync();
  window.addEventListener('scroll', sync, { passive: true });
}

function initHeroSpotlight(): void {
  const hero = document.querySelector<HTMLElement>('.hero');
  if (!hero) return;

  const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
  const coarsePointer = window.matchMedia('(pointer: coarse)');
  if (reducedMotion.matches || coarsePointer.matches) return;

  let frame = 0;
  let nextX = 0;
  let nextY = 0;

  const apply = (): void => {
    frame = 0;
    hero.style.setProperty('--hero-x', `${nextX}px`);
    hero.style.setProperty('--hero-y', `${nextY}px`);
  };

  const onMove = (event: PointerEvent): void => {
    const rect = hero.getBoundingClientRect();
    nextX = Math.round(event.clientX - rect.left);
    nextY = Math.round(event.clientY - rect.top);
    hero.classList.add('is-spotlight');
    if (!frame) frame = window.requestAnimationFrame(apply);
  };

  const onLeave = (): void => {
    hero.classList.remove('is-spotlight');
    if (frame) {
      window.cancelAnimationFrame(frame);
      frame = 0;
    }
  };

  hero.addEventListener('pointermove', onMove, { passive: true });
  hero.addEventListener('pointerleave', onLeave, { passive: true });
  hero.addEventListener('pointercancel', onLeave, { passive: true });
}

function initCardSpotlights(): void {
  const reducedMotion = window.matchMedia('(prefers-reduced-motion: reduce)');
  const finePointer = window.matchMedia('(hover: hover) and (pointer: fine)');
  if (reducedMotion.matches || !finePointer.matches) return;

  const cards = document.querySelectorAll<HTMLElement>(
    '.bento-card, .split-card, .safety-point',
  );

  cards.forEach((card) => {
    let frame = 0;
    let nextX = 0;
    let nextY = 0;

    const apply = (): void => {
      frame = 0;
      card.style.setProperty('--mx', `${nextX}px`);
      card.style.setProperty('--my', `${nextY}px`);
    };

    card.addEventListener(
      'pointermove',
      (event: PointerEvent) => {
        const rect = card.getBoundingClientRect();
        nextX = Math.round(event.clientX - rect.left);
        nextY = Math.round(event.clientY - rect.top);
        if (!frame) frame = window.requestAnimationFrame(apply);
      },
      { passive: true },
    );

    card.addEventListener(
      'pointerleave',
      () => {
        if (frame) {
          window.cancelAnimationFrame(frame);
          frame = 0;
        }
      },
      { passive: true },
    );
  });
}

function initSite(): void {
  initThemeToggle();
  initNavbarScroll();
  initHeroSpotlight();
  initCardSpotlights();
  initMobileMenu();
  initCopyButtons();
  initFooterYear();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', initSite, { once: true });
} else {
  initSite();
}

export {};
