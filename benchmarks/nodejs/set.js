const s = new Set();
for (let i = 0; i < 256; i++) s.add(i * 2);
let hits = 0;
for (let r = 0; r < 5000; r++) {
  if (s.has((r * 13) % 512)) hits++;
}
console.log(hits);
