// A flock of small birds in the hero. They fly around the demo window, never behind it, and
// scatter once they are past the hero. The cursor is the kestrel: birds flee it and flush amber.
// Drawn as canvas paths so the edges stay sharp at any pixel density. Distances are CSS pixels.
const MAX_COUNT = 150;
const SIGHT = 56;
const PERSONAL_SPACE = 30;
const CRUISE = 62;
const FEAR_RADIUS = 130;
const EDGE = 60;
const BODY = 10;
const NARROWEST_GAP = 80;
const SHADES = 12;

type Rgb = [number, number, number];

// The logo's facets: light and dark blue for calm, light and dark amber for alarmed.
const LIGHT: [Rgb, Rgb] = [[56, 189, 248], [245, 158, 11]];
const DARK: [Rgb, Rgb] = [[2, 132, 199], [217, 119, 6]];

interface Box {
  left: number;
  right: number;
  top: number;
  bottom: number;
}

interface Bird {
  x: number;
  y: number;
  vx: number;
  vy: number;
  fear: number;
  flap: number;
}

function ramp([from, to]: [Rgb, Rgb]): string[] {
  return Array.from({ length: SHADES }, (_, i) => {
    const t = i / (SHADES - 1);
    return `rgb(${from.map((c, k) => Math.round(c + (to[k] - c) * t)).join(' ')})`;
  });
}

// Gentle at the start of the edge zone, strong near the edge itself.
function push(depth: number): number {
  return depth > 0 ? 900 * (depth / EDGE) ** 2 : 0;
}

// How far a bird is inside the box grown by `margin`, and the shortest way out.
function wayOut(bird: Bird, box: Box, margin: number): { depth: number; x: number; y: number } {
  return [
    { depth: bird.x - box.left + margin, x: -1, y: 0 },
    { depth: box.right + margin - bird.x, x: 1, y: 0 },
    { depth: bird.y - box.top + margin, x: 0, y: -1 },
    { depth: box.bottom + margin - bird.y, x: 0, y: 1 },
  ].reduce((a, b) => (b.depth < a.depth ? b : a));
}

function spawn(width: number, height: number): Bird[] {
  const groups = [0.25, 0.52, 0.8].map((x) => ({
    x: x * width,
    y: (0.25 + Math.random() * 0.5) * height,
    heading: Math.random() * Math.PI * 2,
  }));
  return Array.from({ length: Math.min(MAX_COUNT, Math.round(width / 10)) }, (_, i) => {
    const group = groups[i % groups.length];
    return {
      x: group.x + (Math.random() - 0.5) * 260,
      y: group.y + (Math.random() - 0.5) * 160,
      vx: Math.cos(group.heading) * CRUISE,
      vy: Math.sin(group.heading) * CRUISE,
      fear: 0,
      flap: Math.random() * 100,
    };
  });
}

function step(
  birds: Bird[],
  width: number,
  height: number,
  demo: Box,
  cursor: { x: number; y: number } | null,
  dt: number,
): void {
  for (const bird of birds) {
    let near = 0;
    let headingX = 0;
    let headingY = 0;
    let centerX = 0;
    let centerY = 0;
    let ax = 0;
    let ay = 0;

    for (const other of birds) {
      if (other === bird) continue;
      const dx = other.x - bird.x;
      const dy = other.y - bird.y;
      const distance = Math.hypot(dx, dy) || 1;
      if (distance > SIGHT) continue;
      near++;
      headingX += other.vx;
      headingY += other.vy;
      centerX += dx;
      centerY += dy;
      if (distance < PERSONAL_SPACE) {
        const push = (1 - distance / PERSONAL_SPACE) * 260;
        ax -= (dx / distance) * push;
        ay -= (dy / distance) * push;
      }
    }
    if (bird.y > demo.top) {
      // Past the hero every bird wanders on its own.
      const turn = Math.sin(bird.flap * 0.15) * 1.5;
      ax -= bird.vy * turn;
      ay += bird.vx * turn;
    } else if (near) {
      ax += (headingX / near - bird.vx) * 1.6 + (centerX / near) * 1.5;
      ay += (headingY / near - bird.vy) * 1.6 + (centerY / near) * 1.5;
    }

    ax += push(EDGE - bird.x) - push(bird.x - width + EDGE);
    ay += push(EDGE - bird.y) - push(bird.y - height + EDGE);
    const away = wayOut(bird, demo, EDGE);
    ax += away.x * push(away.depth);
    ay += away.y * push(away.depth);

    bird.fear *= Math.exp(-1.1 * dt);
    if (cursor) {
      const dx = bird.x - cursor.x;
      const dy = bird.y - cursor.y;
      const distance = Math.hypot(dx, dy) || 1;
      if (distance < FEAR_RADIUS) {
        const threat = 1 - distance / FEAR_RADIUS;
        ax += (dx / distance) * threat * 1500;
        ay += (dy / distance) * threat * 1500;
        bird.fear = Math.max(bird.fear, Math.min(1, threat * 2));
      }
    }

    bird.vx += ax * dt;
    bird.vy += ay * dt;
    const speed = Math.hypot(bird.vx, bird.vy) || 1;
    const top = CRUISE * (1 + bird.fear * 2.2);
    const limited = Math.min(Math.max(speed, CRUISE * 0.7), top);
    bird.vx *= limited / speed;
    bird.vy *= limited / speed;
    bird.x += bird.vx * dt;
    bird.y += bird.vy * dt;
    const out = wayOut(bird, demo, BODY);
    if (out.depth > 0) {
      bird.x += out.x * out.depth;
      bird.y += out.y * out.depth;
    }
    bird.x = Math.min(Math.max(bird.x, BODY), width - BODY);
    bird.y = Math.min(Math.max(bird.y, BODY), height - BODY);
    bird.flap += dt * (7 + bird.fear * 16);
  }
}

export function startFlock(canvas: HTMLCanvasElement, section: HTMLElement, demoWindow: HTMLElement): void {
  const context = canvas.getContext('2d');
  if (!context) return;

  const light = ramp(LIGHT);
  const dark = ramp(DARK);
  let width = canvas.clientWidth;
  let height = canvas.clientHeight;
  // Top and bottom come from the section, because the window slides in on load.
  const measureDemo = (): Box => {
    const origin = canvas.getBoundingClientRect();
    const around = section.getBoundingClientRect();
    const { left, right } = demoWindow.getBoundingClientRect();
    const blocked = left < NARROWEST_GAP;
    return {
      left: blocked ? -EDGE * 2 : left - origin.left,
      right: blocked ? width + EDGE * 2 : right - origin.left,
      top: around.top - origin.top,
      bottom: blocked ? height + EDGE * 2 : around.bottom - origin.top,
    };
  };
  let demo = measureDemo();
  let cursor: { x: number; y: number } | null = null;
  let last = 0;
  let frame = 0;
  const birds = spawn(width, demo.top);

  const wing = (bird: Bird, side: 1 | -1, color: string): void => {
    const span = side * (6.5 + Math.sin(bird.flap) * 2.5);
    context.fillStyle = color;
    context.beginPath();
    context.moveTo(8, 0);
    context.lineTo(-3, span);
    context.lineTo(-1.5, side * 1.5);
    context.lineTo(-6, 0);
    context.fill();
  };

  const draw = (now: number): void => {
    frame = requestAnimationFrame(draw);
    step(birds, width, height, demo, cursor, Math.min((now - last) / 1000, 1 / 30));
    last = now;

    const ratio = canvas.width / width;
    context.setTransform(1, 0, 0, 1, 0, 0);
    context.clearRect(0, 0, canvas.width, canvas.height);
    for (const bird of birds) {
      const speed = Math.hypot(bird.vx, bird.vy) || 1;
      const cos = (bird.vx / speed) * ratio;
      const sin = (bird.vy / speed) * ratio;
      context.setTransform(cos, sin, -sin, cos, bird.x * ratio, bird.y * ratio);
      const shade = Math.round(bird.fear * (SHADES - 1));
      wing(bird, -1, light[shade]);
      wing(bird, 1, dark[shade]);
    }
  };

  new ResizeObserver(() => {
    width = canvas.clientWidth;
    height = canvas.clientHeight;
    demo = measureDemo();
    canvas.width = Math.round(width * devicePixelRatio);
    canvas.height = Math.round(height * devicePixelRatio);
  }).observe(canvas);

  // Stop drawing once the hero and the demo are scrolled away.
  new IntersectionObserver(([entry]) => {
    cancelAnimationFrame(frame);
    if (!entry.isIntersecting) return;
    last = performance.now();
    frame = requestAnimationFrame(draw);
  }).observe(canvas);

  window.addEventListener(
    'pointermove',
    (event) => {
      const rect = canvas.getBoundingClientRect();
      cursor = { x: event.clientX - rect.left, y: event.clientY - rect.top };
    },
    { passive: true },
  );
  document.documentElement.addEventListener('pointerleave', () => {
    cursor = null;
  });

  canvas.classList.add('is-ready');
}
