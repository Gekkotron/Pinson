// Run with: node --test 'tests/web/*.test.mjs'
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { artworkAt, artworkFallback, coverPx, drawnPx, rememberDrawnPx, rememberShown, shownSrc } from '../../web/js/artwork.js';

const HQ = 'https://i.ytimg.com/vi/GP7aP67qQjQ/hqdefault.jpg?sqp=-oaymwEWCJADEOEBIAQqCggAEOADGC0guwJIWg&rs=AMzJL3lq';
const LH3 = 'https://lh3.googleusercontent.com/abc=w544-h544-l90-rj';

test('Google covers are resized as before', () => {
  assert.equal(artworkAt(LH3, 120), 'https://lh3.googleusercontent.com/abc=w120-h120-l90-rj');
  assert.equal(artworkAt('https://yt3.googleusercontent.com/x=w60-h60', 1200), 'https://yt3.googleusercontent.com/x=w1200-h1200');
  assert.equal(artworkFallback(LH3), null);
});

test('a big video cover asks for the 1280x720 frame', () => {
  assert.equal(artworkAt(HQ, 1200), 'https://i.ytimg.com/vi/GP7aP67qQjQ/maxresdefault.jpg');
  assert.equal(artworkAt('https://i.ytimg.com/vi/ki0Ocze98U8/sddefault.jpg?sqp=x', 600), 'https://i.ytimg.com/vi/ki0Ocze98U8/maxresdefault.jpg');
});

test('a small video cover uses the bar-free 320x180 frame', () => {
  assert.equal(artworkAt(HQ, 120), 'https://i.ytimg.com/vi/GP7aP67qQjQ/mqdefault.jpg');
  assert.equal(artworkAt(HQ, 320), 'https://i.ytimg.com/vi/GP7aP67qQjQ/mqdefault.jpg');
});

test('the fallback for a missing 1280x720 frame is the 320x180 one', () => {
  assert.equal(artworkFallback('https://i.ytimg.com/vi/ki0Ocze98U8/maxresdefault.jpg'), 'https://i.ytimg.com/vi/ki0Ocze98U8/mqdefault.jpg');
  assert.equal(artworkFallback('https://i.ytimg.com/vi/ki0Ocze98U8/mqdefault.jpg'), null);
});

test('other or empty URLs are left alone', () => {
  for (const u of ['https://i.ytimg.com/an_webp/x/mqdefault_6s.webp', 'https://example.com/a.jpg', '', null]) {
    assert.equal(artworkAt(u, 1200), u);
    assert.equal(artworkFallback(u), null);
  }
});

test('a cover shown once is remembered with the URL that loaded', () => {
  const big = 'https://i.ytimg.com/vi/ki0Ocze98U8/maxresdefault.jpg';
  const small = 'https://i.ytimg.com/vi/ki0Ocze98U8/mqdefault.jpg';
  assert.equal(shownSrc(big), null);
  rememberShown(big, small); // the 1280x720 frame was missing
  assert.equal(shownSrc(big), small);
  rememberShown(LH3, LH3);
  assert.equal(shownSrc(LH3), LH3);
  rememberShown('', LH3);
  assert.equal(shownSrc(''), null);
});

test('a cover is asked for at its drawn size, rounded up to a shared step', () => {
  assert.equal(coverPx(170, 1), 240); // a phone tile on a 1x screen
  assert.equal(coverPx(170, 2), 360); // the same tile on a 2x screen
  assert.equal(coverPx(200, 2), 480); // album header
  assert.equal(coverPx(390, 2), 960); // phone Now cover
  assert.equal(coverPx(48, 2), 120); // a song row
  assert.equal(coverPx(24, 2), 120); // a mosaic quarter: never below the smallest step
});

test('screens denser than 2x get the 2x size: sharper is not worth the bytes', () => {
  assert.equal(coverPx(170, 3), coverPx(170, 2));
  assert.equal(coverPx(120, 0), 120); // unknown density counts as 1x
});

test('the largest cover asked for is 1200 px', () => {
  assert.equal(coverPx(900, 2), 1200);
  assert.equal(coverPx(5000, 1), 1200);
});

test('a cover remembers the largest size it was drawn at', () => {
  const url = 'https://lh3.googleusercontent.com/drawn=w544-h544-l90-rj';
  assert.equal(drawnPx(url), null);
  rememberDrawnPx(url, 360);
  rememberDrawnPx(url, 240); // a smaller draw does not forget the 360 px one in the cache
  assert.equal(drawnPx(url), 360);
  rememberDrawnPx(url, 960);
  assert.equal(drawnPx(url), 960);
  rememberDrawnPx('', 360);
  assert.equal(drawnPx(''), null);
});

test('artist photos with an =sN size are resized too', () => {
  assert.equal(artworkAt('https://yt3.ggpht.com/r3Bm=s1200', 360), 'https://yt3.ggpht.com/r3Bm=s360');
  assert.equal(artworkAt('https://yt3.googleusercontent.com/aH8O=s1200', 240), 'https://yt3.googleusercontent.com/aH8O=s240');
  assert.equal(artworkAt('https://yt3.ggpht.com/x=w60-h60-l90-rj', 480), 'https://yt3.ggpht.com/x=w480-h480-l90-rj');
  // `-s-` inside a w/h suffix is not a size.
  assert.equal(artworkAt('https://yt3.googleusercontent.com/d=w1200-h1200-s-l90-rj', 360), 'https://yt3.googleusercontent.com/d=w360-h360-s-l90-rj');
});
