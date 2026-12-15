s = set()
for i in range(256):
    s.add(i * 2)
hits = 0
for r in range(5000):
    if ((r * 13) % 512) in s:
        hits += 1
print(hits)
