// Cover URLs sized for where they are drawn.

const RESIZABLE = /^https?:\/\/((lh3|yt3)\.googleusercontent|yt3\.ggpht)\.com\//;
// A music video's thumbnail. YouTube Music sends `hqdefault`/`sddefault` (4:3 with black bars
// baked in above and below the 16:9 picture); the same video has bar-free 16:9 frames.
const VIDEO_THUMB = /^https?:\/\/i\.ytimg\.com\/vi(?:_webp)?\/([\w-]{11})\//;
const video = (id, name) => `https://i.ytimg.com/vi/${id}/${name}.jpg`;

/**
 * `url` asking the image host for about `px`×`px`: Google's `=wN-hN` (covers) or `=sN` (artist
 * photos) suffix; a video thumbnail becomes the bar-free 320×180 frame (always there) or, above
 * 320 px, the 1280×720 one (missing for some videos: see `artworkFallback`). Other URLs unchanged.
 */
export function artworkAt(url, px) {
  if (!url) return url;
  if (RESIZABLE.test(url)) return url.replace(/=w\d+-h\d+/, `=w${px}-h${px}`).replace(/=s\d+(?=-|$)/, `=s${px}`);
  const m = VIDEO_THUMB.exec(url);
  if (m) return video(m[1], px > 320 ? 'maxresdefault' : 'mqdefault');
  return url;
}

/** What to show when `src` (from `artworkAt`) is missing: the 320×180 frame for a 1280×720 one, else null. */
export function artworkFallback(src) {
  const m = src && VIDEO_THUMB.exec(src);
  return m && src.endsWith('/maxresdefault.jpg') ? video(m[1], 'mqdefault') : null;
}

/** YouTube answers a missing frame with a 120×90 grey placeholder (status 404, but it may still load). */
export const isMissingFrame = (img) => img.naturalWidth > 0 && img.naturalWidth <= 120 && artworkFallback(img.currentSrc || img.src) != null;

// Covers already on screen once, by the URL asked for → the URL that loaded (the 320×180 frame
// when the 1280×720 one was missing). A list rebuilt for a new state (Crossfade, a heart, a
// move...) makes new <img>s; for these they start shown instead of fading in from blank again.
const shown = new Map();

/** Remembers that `asked` (from `artworkAt`) was drawn, as `loaded` (the URL that actually loaded). */
export function rememberShown(asked, loaded) {
  if (asked && loaded) shown.set(asked, loaded);
}

/** The URL `asked` was last drawn from, or null if it was never shown. */
export const shownSrc = (asked) => shown.get(asked) ?? null;

/**
 * The sizes covers are asked for. Few of them, so one download serves every list the cover
 * appears in (the browser keeps Google's covers for a day).
 */
const STEPS = [120, 240, 360, 480, 720, 960, 1200];

/**
 * Pixels to ask for a cover drawn `cssPx` wide on a `dpr` screen: the next step up from its
 * device pixels, counting at most 2 per CSS pixel (a 3x phone shows no difference on a cover,
 * and the file is twice as big).
 */
export function coverPx(cssPx, dpr = 1) {
  const want = cssPx * Math.min(Math.max(dpr || 1, 1), 2);
  return STEPS.find((s) => s >= want) ?? STEPS[STEPS.length - 1];
}

// Covers that fill their box, by artwork URL → the largest size drawn (it is in the cache).
const drawn = new Map();

/** Remembers that the cover at `url` was drawn at `px` (keeps the largest). */
export function rememberDrawnPx(url, px) {
  if (url && px > (drawn.get(url) || 0)) drawn.set(url, px);
}

/** The largest size the cover at `url` was drawn at, or null. */
export const drawnPx = (url) => drawn.get(url) ?? null;
