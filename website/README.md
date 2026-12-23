# Kestrel Website

Static marketing site for [Kestrel](https://usekestrel.dev), built with **Astro 7**, **Tailwind CSS 4**, and **TypeScript**.

## Commands

```sh
npm install
npm run dev       # local dev server
npm run build     # static production build -> dist/
npm run preview   # preview the production build
npm run check     # astro + TypeScript diagnostics
```

## Deployment

- **Cloudflare Pages:** build command `npm run build`, output directory `dist`. Node 24 is pinned in `.node-version` (Astro 7 requires Node `>=22.23.4`).
- **GitHub Pages:** publish the contents of `dist/` (the build includes `.nojekyll`). The canonical site URL is `https://usekestrel.dev`.
