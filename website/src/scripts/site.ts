import { startFlock } from './flock';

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

// The hero flock reacts to the mouse, so it stays off on touch devices.
function initFlock(): void {
  const canvas = document.querySelector<HTMLCanvasElement>('[data-flock]');
  const wanted = window.matchMedia(
    '(hover: hover) and (pointer: fine) and (prefers-reduced-motion: no-preference)',
  ).matches;
  const section = document.querySelector<HTMLElement>('#workbench');
  const demoWindow = document.querySelector<HTMLElement>('#wb-window');
  if (canvas && section && demoWindow && wanted) startFlock(canvas, section, demoWindow);
}

function initSite(): void {
  initNavbarScroll();
  initMobileMenu();
  initCopyButtons();
  initFooterYear();
  initFlock();
}

if (document.readyState === 'loading') {
  document.addEventListener('DOMContentLoaded', initSite, { once: true });
} else {
  initSite();
}

export {};
