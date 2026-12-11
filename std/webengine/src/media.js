// SPDX-License-Identifier: Apache-2.0
// NEOWEBE's media reporter (browser WB7c), injected into every page as a user script. It reports the page's media to
// NEOWEB as a console line (neoweb_core::media::MARK: playing, position, duration, buffered end in ms, volume 0-100)
// on play, pause, seek and volume changes and about once a second while it plays, and does NEOWEB's MediaOp
// (__neoweb_media). A page can write the same line: all it gets is our controls showing its numbers and the screen on.
(() => {
  if (window.__neoweb_media) return;
  // the page may wrap console.log later
  const log = console.log.bind(console);
  let cur = null, at = 0;
  // the full-screen element's video (YouTube puts a box full screen), else the one playing or last played
  const pick = () => {
    const f = document.fullscreenElement;
    const v = f && (f instanceof HTMLMediaElement ? f : f.querySelector('video'));
    return v || cur;
  };
  const ms = s => (isFinite(s) && s > 0 ? Math.round(s * 1000) : 0);
  const report = force => {
    const m = pick();
    const now = Date.now();
    if (!m || (!force && now - at < 1000)) return;
    at = now;
    const b = m.buffered;
    const end = b && b.length ? b.end(b.length - 1) : 0;
    const playing = m.paused || m.ended ? 0 : 1;
    const volume = m.muted ? 0 : Math.round(m.volume * 100);
    log('neoweb:media ' + [playing, ms(m.currentTime), ms(m.duration), ms(end), volume].join(' '));
  };
  // media events don't bubble: caught on the way down
  for (const t of ['play', 'playing', 'pause', 'ended', 'seeked', 'volumechange', 'durationchange', 'emptied'])
    addEventListener(t, e => {
      if (!(e.target instanceof HTMLMediaElement)) return;
      if (t === 'play' || t === 'playing' || !cur) cur = e.target;
      if (e.target === pick()) report(true);
    }, true);
  for (const t of ['timeupdate', 'progress'])
    addEventListener(t, e => { if (e.target === pick()) report(false); }, true);
  addEventListener('fullscreenchange', () => report(true), true);
  // NEOWEB's MediaOp: 0 play, 1 pause, 2 seek to v ms, 3 volume v (0 mutes)
  window.__neoweb_media = (op, v) => {
    // a pause is for the whole page (a tab left or closed, NEOWEB hidden), not just the picked element
    if (op === 1) return document.querySelectorAll('video,audio').forEach(e => e.pause());
    const m = pick();
    if (!m) return;
    if (op === 0) m.play().catch(() => {});
    else if (op === 2) m.currentTime = v / 1000;
    else if (op === 3) {
      m.muted = v === 0;
      if (v > 0) m.volume = v / 100;
    }
  };
})();
