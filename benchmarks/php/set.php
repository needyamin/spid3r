<?php
function run() {
    $s = [];
    for ($i = 0; $i < 256; $i++) $s[$i * 2] = true;
    $hits = 0;
    for ($r = 0; $r < 5000; $r++) {
        if (isset($s[($r * 13) % 512])) $hits++;
    }
    echo $hits . PHP_EOL;
}
run();
