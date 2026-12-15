hits = 0
for r in range(100000):
    a = r % 97
    b = (r * 3) % 97
    if a == b:
        hits += 1
    if str(a) == "42":
        hits += 1
print(hits)
