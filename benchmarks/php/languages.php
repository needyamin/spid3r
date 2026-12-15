<?php
declare(strict_types=1);

function fibonacci(int $n): int {
    if ($n < 2) {
        return $n;
    }
    return fibonacci($n - 1) + fibonacci($n - 2);
}

function loops(int $u): int {
    $r = 7919;
    $a = array_fill(0, 10000, 0);
    for ($i = 0; $i < 10000; $i++) {
        $acc = $a[$i];
        for ($j = 0; $j < 10000; $j++) {
            $acc += ($j % $u);
        }
        $a[$i] = $acc + $r;
    }
    return $a[$r];
}

function min3(int $a, int $b, int $c): int {
    $m = $a;
    if ($b < $m) $m = $b;
    if ($c < $m) $m = $c;
    return $m;
}

function lev(string $s1, string $s2): int {
    if (strlen($s1) <= strlen($s2)) {
        $str1 = $s1;
        $str2 = $s2;
    } else {
        $str1 = $s2;
        $str2 = $s1;
    }
    $m = strlen($str1);
    $n = strlen($str2);
    $prev = range(0, $m);
    $curr = array_fill(0, $m + 1, 0);
    for ($i = 1; $i <= $n; $i++) {
        $curr[0] = $i;
        for ($j = 1; $j <= $m; $j++) {
            $cost = ($str1[$j - 1] === $str2[$i - 1]) ? 0 : 1;
            $curr[$j] = min3($prev[$j] + 1, $curr[$j - 1] + 1, $prev[$j - 1] + $cost);
        }
        $tmp = $prev;
        $prev = $curr;
        $curr = $tmp;
    }
    return $prev[$m];
}

$mode = $argv[1] ?? "";
if ($mode === "hello-world") {
    $t0 = hrtime(true);
    echo "Hello, World!\n";
    $dt = hrtime(true) - $t0;
    echo "RESULT=hello\n";
    echo "WORK_NS=" . $dt . "\n";
} elseif ($mode === "fibonacci") {
    $n = (int)($argv[2] ?? 32);
    $t0 = hrtime(true);
    $r = fibonacci($n);
    $dt = hrtime(true) - $t0;
    echo "RESULT=" . $r . "\n";
    echo "WORK_NS=" . $dt . "\n";
} elseif ($mode === "loops") {
    $u = (int)($argv[2] ?? 40);
    $t0 = hrtime(true);
    $r = loops($u);
    $dt = hrtime(true) - $t0;
    echo "RESULT=" . $r . "\n";
    echo "WORK_NS=" . $dt . "\n";
} elseif ($mode === "levenshtein") {
    $path = $argv[2] ?? "benchmarks/data/lev20.txt";
    $raw = file_get_contents($path);
    $words = preg_split('/\s+/', trim($raw), -1, PREG_SPLIT_NO_EMPTY);
    $t0 = hrtime(true);
    $total = 0;
    $wc = count($words);
    for ($x = 0; $x < $wc; $x++) {
        for ($y = $x + 1; $y < $wc; $y++) {
            $total += lev($words[$x], $words[$y]);
        }
    }
    $dt = hrtime(true) - $t0;
    echo "RESULT=" . $total . "\n";
    echo "WORK_NS=" . $dt . "\n";
    echo "WORDS=" . $wc . "\n";
} else {
    fwrite(STDERR, "unknown mode: $mode\n");
    exit(2);
}
