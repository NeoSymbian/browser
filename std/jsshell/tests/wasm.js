// SPDX-License-Identifier: Apache-2.0
// WebAssembly without signals (WB10j): a module built here from bytes; calls, every trap kind the engine turns into a
// call on Symbian (unreachable, out of bounds, divide, overflow, a bad indirect call, stack overflow), an interrupt
// that resumes a running loop, and memory.grow (the memory moves) up to its maximum. Each trap must arrive as a JS
// exception and leave the instance usable. Natives: requestInterrupt(), interrupts() (lib.rs).
"use strict";
assertEq(typeof WebAssembly, "object", "WebAssembly");

function leb(n) { // unsigned LEB128
  const out = [];
  do { let b = n & 0x7f; n >>>= 7; if (n) b |= 0x80; out.push(b); } while (n);
  return out;
}
function sleb(n) { // signed LEB128 (i32)
  const out = [];
  for (;;) {
    const b = n & 0x7f; n >>= 7;
    if ((n === 0 && !(b & 0x40)) || (n === -1 && (b & 0x40))) { out.push(b); return out; }
    out.push(b | 0x80);
  }
}
function str(s) { return [...leb(s.length), ...[...s].map((c) => c.charCodeAt(0))]; }
function vec(items) { return [...leb(items.length), ...items.flat()]; }
function section(id, body) { return [id, ...leb(body.length), ...body]; }

const I32 = 0x7f;
const types = [
  [0x60, ...vec([I32, I32]), ...vec([I32])], // 0: (i32, i32) -> i32
  [0x60, 0, 0], // 1: () -> ()
  [0x60, ...vec([I32]), ...vec([I32])], // 2: (i32) -> i32
  [0x60, ...vec([I32, I32]), 0], // 3: (i32, i32) -> ()
  [0x60, 0, ...vec([I32])], // 4: () -> i32
];
// function 0 is the import env.tick; ours start at 1
const funcs = [
  // name, type, locals, body
  ["add", 0, [], [0x20, 0, 0x20, 1, 0x6a]],
  ["trap", 1, [], [0x00]],
  ["load", 2, [], [0x20, 0, 0x28, 2, 0]],
  ["div", 0, [], [0x20, 0, 0x20, 1, 0x6d]],
  // rec(x) = rec(x) + 1: no end but the stack
  ["rec", 2, [], [0x20, 0, 0x10, 5, 0x41, 1, 0x6a]],
  // loop(n): s += i for i < n, calling tick at i == 1000; locals 1 = i, 2 = s
  ["loop", 2, [[2, I32]], [
    0x03, 0x40, // loop
    0x20, 1, 0x41, ...sleb(1000), 0x46, 0x04, 0x40, 0x10, 0, 0x0b, // if i == 1000: call tick
    0x20, 2, 0x20, 1, 0x6a, 0x21, 2, // s += i
    0x20, 1, 0x41, 1, 0x6a, 0x22, 1, // i += 1 (tee)
    0x20, 0, 0x49, 0x0d, 0, // br_if i < n (unsigned)
    0x0b, 0x20, 2]],
  ["grow", 2, [], [0x20, 0, 0x40, 0]],
  ["store", 3, [], [0x20, 0, 0x20, 1, 0x36, 2, 0]],
  ["size", 4, [], [0x3f, 0]],
  // callBad(i): table[i] called as (i32) -> i32; slot 0 holds add, slot 1 is null
  ["callBad", 2, [], [0x41, 7, 0x20, 0, 0x11, 2, 0]],
];
const code = funcs.map(([, , locals, body]) => {
  const f = [...vec(locals.map(([n, t]) => [...leb(n), t])), ...body, 0x0b];
  return [...leb(f.length), ...f];
});
const bytes = new Uint8Array([
  0x00, 0x61, 0x73, 0x6d, 1, 0, 0, 0,
  ...section(1, vec(types)),
  ...section(2, vec([[...str("env"), ...str("tick"), 0x00, 1]])),
  ...section(3, vec(funcs.map(([, type]) => leb(type)))),
  ...section(4, vec([[0x70, 0x00, 2]])), // table: 2 funcrefs
  ...section(5, vec([[0x01, 1, 4]])), // memory: 1 page, at most 4
  ...section(7, vec([
    ...funcs.map(([name], i) => [...str(name), 0x00, ...leb(i + 1)]),
    [...str("mem"), 0x02, 0],
  ])),
  ...section(9, vec([[0x00, 0x41, 0, 0x0b, ...vec([leb(1)])]])), // table[0] = add
  ...section(10, vec(code)),
]);

let ticks = 0;
const w = new WebAssembly.Instance(new WebAssembly.Module(bytes), {
  env: { tick() { ticks++; requestInterrupt(); } },
}).exports;

function trapsWith(f, ctor, text, what) {
  const e = assertThrows(f, ctor, what);
  if (!String(e.message).includes(text)) throw new Error(what + ": message " + describe(e.message));
}

// calls, then enough of them for the optimizing tier
assertEq(w.add(2, 3), 5, "add");
let sum = 0;
for (let i = 0; i < 100000; i++) sum = w.add(sum, i) | 0;
assertEq(sum, 704982704, "add x 100000");

// every trap kind arrives as an exception
trapsWith(() => w.trap(), WebAssembly.RuntimeError, "unreachable", "unreachable");
trapsWith(() => w.load(65536), WebAssembly.RuntimeError, "out of bounds", "load past the end");
trapsWith(() => w.load(-1), WebAssembly.RuntimeError, "out of bounds", "load at 4 GiB - 1");
trapsWith(() => w.div(1, 0), WebAssembly.RuntimeError, "divide by zero", "divide by zero");
trapsWith(() => w.div(-2147483648, -1), WebAssembly.RuntimeError, "overflow", "i32 overflow");
trapsWith(() => w.callBad(0), WebAssembly.RuntimeError, "signature mismatch", "indirect call, wrong type");
trapsWith(() => w.callBad(1), WebAssembly.RuntimeError, "null", "indirect call to null");
trapsWith(() => w.callBad(2), WebAssembly.RuntimeError, "out of bounds", "indirect call past the table");
trapsWith(() => w.rec(0), InternalError, "recursion", "stack overflow");
assertEq(w.add(40, 2), 42, "usable after the traps");

// an interrupt requested from inside the loop: the loop's check traps, the callback runs, the loop resumes with
// its registers intact
const before = interrupts();
assertEq(w.loop(100000), 704982704, "loop sum across an interrupt");
assertEq(ticks, 1, "tick");
assertEq(interrupts() > before, true, "the interrupt callback ran");

// memory: in bounds, then grown (moved, contents kept), then held at its maximum
w.store(65532, 7);
assertEq(w.load(65532), 7, "last word");
assertEq(w.grow(1), 1, "grow 1 -> 2 pages");
assertEq(w.size(), 2, "2 pages");
assertEq(w.mem.buffer.byteLength, 131072, "buffer after grow");
assertEq(w.load(65532), 7, "contents kept by the grow");
assertEq(w.load(65536), 0, "new page reads zero");
trapsWith(() => w.load(131072), WebAssembly.RuntimeError, "out of bounds", "load past the grown end");
assertEq(w.grow(3), -1, "grow past the maximum fails");
assertEq(w.grow(2), 2, "grow to the maximum");
assertEq(w.size(), 4, "4 pages");
trapsWith(() => w.load(262144), WebAssembly.RuntimeError, "out of bounds", "load past the maximum");
assertEq(new Uint32Array(w.mem.buffer)[16383], 7, "JS view of the moved memory");
