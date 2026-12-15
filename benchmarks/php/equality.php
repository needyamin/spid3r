<?php
function run() {
    $hits = 0;
    for ($r = 0; $r < 100000; $r++) {
        $a = $r % 97;
        $b = ($r * 3) % 97;
        if ($a === $b) $hits++;
        if (strval($a) === "42") $hits++;
    }
    echo $hits . PHP_EOL;
}
run();
