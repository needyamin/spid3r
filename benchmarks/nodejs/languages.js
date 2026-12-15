"use strict";
const fs = require("fs");

function fibonacci(n) {
  if (n < 2) return n;
  return fibonacci(n - 1) + fibonacci(n - 2);
}

function loops(u) {
  const r = 7919;
  const a = new Float64Array(10000);
  for (let i = 0; i < 10000; i++) {
    let ai = a[i];
    for (let j = 0; j < 10000; j++) {
      ai = ai + (j % u);
    }
    a[i] = ai + r;
  }
  return a[r];
}

function min3(a, b, c) {
  let m = a;
  if (b < m) m = b;
  if (c < m) m = c;
  return m;
}

function lev(s1, s2) {
  let str1 = s1, str2 = s2;
  if (s1.length > s2.length) { str1 = s2; str2 = s1; }
  const m = str1.length, n = str2.length;
  let prev = new Int32Array(m + 1);
  let curr = new Int32Array(m + 1);
  for (let i = 0; i <= m; i++) prev[i] = i;
  for (let i = 1; i <= n; i++) {
    curr[0] = i;
    for (let j = 1; j <= m; j++) {
      const cost = str1.charCodeAt(j - 1) === str2.charCodeAt(i - 1) ? 0 : 1;
      curr[j] = min3(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost);
    }
    const t = prev; prev = curr; curr = t;
  }
  return prev[m];
}

const mode = process.argv[2];
if (mode === "hello-world") {
  const t0 = process.hrtime.bigint();
  console.log("Hello, World!");
  const dt = process.hrtime.bigint() - t0;
  console.log("RESULT=hello");
  console.log("WORK_NS=" + dt.toString());
} else if (mode === "fibonacci") {
  const n = Number(process.argv[3] || 32);
  const t0 = process.hrtime.bigint();
  const r = fibonacci(n);
  const dt = process.hrtime.bigint() - t0;
  console.log("RESULT=" + r);
  console.log("WORK_NS=" + dt.toString());
} else if (mode === "loops") {
  const u = Number(process.argv[3] || 40);
  const t0 = process.hrtime.bigint();
  const r = loops(u);
  const dt = process.hrtime.bigint() - t0;
  console.log("RESULT=" + r);
  console.log("WORK_NS=" + dt.toString());
} else if (mode === "levenshtein") {
  const path = process.argv[3] || "benchmarks/data/lev20.txt";
  const words = fs.readFileSync(path, "utf8").split(/\s+/).filter(Boolean);
  const t0 = process.hrtime.bigint();
  let total = 0;
  for (let x = 0; x < words.length; x++) {
    for (let y = x + 1; y < words.length; y++) {
      total += lev(words[x], words[y]);
    }
  }
  const dt = process.hrtime.bigint() - t0;
  console.log("RESULT=" + total);
  console.log("WORK_NS=" + dt.toString());
  console.log("WORDS=" + words.length);
} else {
  process.exit(2);
}
