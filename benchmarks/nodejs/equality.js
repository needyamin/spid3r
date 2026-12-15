let hits = 0;
for (let r = 0; r < 100000; r++) {
  const a = r % 97;
  const b = (r * 3) % 97;
  if (a === b) hits++;
  if (String(a) === "42") hits++;
}
console.log(hits);
