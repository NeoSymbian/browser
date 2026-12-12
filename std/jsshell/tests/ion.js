// SPDX-License-Identifier: Apache-2.0
// Ion (WB10i): hot loops that reach the optimizing tier (`jsshell --ion`), each checked against a known result;
// then the paths away from Ion code: a type guard failing (bailout), a prototype change (invalidation), int32
// overflow into doubles and an exception thrown from a hot loop.
"use strict";

function sumSquares(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s = (s + i * i) | 0;
  return s;
}
for (let k = 0; k < 40; k++) assertEq(sumSquares(10000), -1724114088, "int loop, round " + k);

function harmonic(n) {
  let s = 0;
  for (let i = 1; i <= n; i++) s += 1 / i;
  return s;
}
assertEq(harmonic(100000).toFixed(9), "12.090146130", "double loop");

const a = new Int32Array(4096);
for (let i = 0; i < a.length; i++) a[i] = i;
function dot(x) {
  let s = 0;
  for (let i = 0; i < x.length; i++) s += x[i] * x[i];
  return s;
}
for (let k = 0; k < 20; k++) assertEq(dot(a), 22898104320, "typed array, round " + k);

// a property read Ion inlines, then the prototype changes under it
class P {
  constructor(x, y) { this.x = x; this.y = y; }
  len2() { return this.x * this.x + this.y * this.y; }
}
const ps = [];
for (let i = 0; i < 1000; i++) ps.push(new P(i % 7, i % 11));
function sumLen(n) {
  let s = 0;
  for (let i = 0; i < n; i++) s += ps[i % ps.length].len2();
  return s;
}
for (let k = 0; k < 10; k++) assertEq(sumLen(10000), 479120, "method calls, round " + k);
P.prototype.len2 = function () { return -1; };
assertEq(sumLen(1000), -1000, "after the prototype change");

// ints until hot, then strings and doubles through the same code
function add(x, y) { return x + y; }
let t = 0;
for (let i = 0; i < 20000; i++) t = add(t, 1);
assertEq(t, 20000, "add on ints");
assertEq(add("a", "b"), "ab", "add on strings after Ion");
assertEq(add(0.5, 0.25), 0.75, "add on doubles after Ion");

// int32 overflow into doubles
function powers() {
  let x = 1;
  for (let i = 0; i < 60; i++) x *= 2;
  return x;
}
for (let k = 0; k < 200; k++) assertEq(powers(), 2 ** 60, "overflow, round " + k);

// an exception out of a hot loop
function throwsAt(n) {
  for (let i = 0; ; i++) if (i === n) throw new Error("at " + i);
}
for (let k = 0; k < 20; k++) {
  const e = assertThrows(() => throwsAt(4999), Error, "throw from a hot loop");
  assertEq(e.message, "at 4999", "the thrown error");
}

function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
assertEq(fib(25), 75025, "recursion");

const xs = Array.from({ length: 10000 }, (_, i) => i);
for (let k = 0; k < 10; k++) {
  assertEq(xs.map((v) => v * 2).filter((v) => v % 3 === 0).reduce((s, v) => s + v, 0), 33336666, "map/filter/reduce");
}

let str = "";
for (let i = 0; i < 20000; i++) str += String.fromCharCode(97 + (i % 26));
let codes = 0;
for (let i = 0; i < str.length; i++) codes += str.charCodeAt(i);
assertEq(str.length, 20000, "string length");
assertEq(codes, 2189940, "string build");
