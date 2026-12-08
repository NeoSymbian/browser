// SPDX-License-Identifier: Apache-2.0
// WB7 test pages (wb7-media.md): a status block and buttons under a <video>, and the type answers.
function say(line) {
  const l = document.getElementById("log");
  l.textContent = (line + "\n" + l.textContent).split("\n").slice(0, 10).join("\n");
}

function watch(v) {
  const s = document.createElement("pre");
  const bar = document.createElement("div");
  const log = document.createElement("pre");
  log.id = "log";
  v.after(bar, s, log);
  const events = ["loadstart", "durationchange", "loadedmetadata", "loadeddata", "canplay", "canplaythrough",
    "play", "playing", "pause", "waiting", "stalled", "seeking", "seeked", "resize", "ended", "emptied", "error"];
  for (const e of events) {
    v.addEventListener(e, () => {
      const why = e === "error" && v.error ? ` ${v.error.code} ${v.error.message}` : "";
      say(`${e}${why} @${v.currentTime.toFixed(2)}`);
    });
  }
  const ranges = (r) => {
    const o = [];
    for (let i = 0; i < r.length; i++) o.push(`${r.start(i).toFixed(1)}-${r.end(i).toFixed(1)}`);
    return o.join(" ") || "none";
  };
  const show = () => {
    s.textContent = `time ${v.currentTime.toFixed(2)} / ${v.duration.toFixed(2)}  ready ${v.readyState}  ` +
      `${v.paused ? "paused" : "playing"}${v.ended ? " ended" : ""}${v.muted ? " muted" : ""}\n` +
      `size ${v.videoWidth}x${v.videoHeight}  buffered ${ranges(v.buffered)}  seekable ${ranges(v.seekable)}`;
  };
  setInterval(show, 250);
  const buttons = [
    ["Play", () => v.play().catch((e) => say(`play: ${e}`))],
    ["Pause", () => v.pause()],
    ["-1 s", () => { v.currentTime = Math.max(0, v.currentTime - 1); }],
    ["+1 s", () => { v.currentTime = v.currentTime + 1; }],
    ["Start", () => { v.currentTime = 0; }],
    ["Mute", () => { v.muted = !v.muted; }],
  ];
  for (const [label, f] of buttons) {
    const b = document.createElement("button");
    b.textContent = label;
    b.onclick = f;
    bar.append(b);
  }
  show();
}

function types(v, list) {
  const p = document.createElement("pre");
  p.textContent = list.map((t) => `${v.canPlayType(t) || "\"\""}  ${t}` +
    (window.MediaSource ? `  MSE ${MediaSource.isTypeSupported(t)}` : "")).join("\n");
  document.body.append(p);
}
