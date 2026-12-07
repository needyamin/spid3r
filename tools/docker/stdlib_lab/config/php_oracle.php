<?php
// Live PHP 8.3 Reference Oracle for Spid3r Phase 3 Real-Server Interop
header('Content-Type: application/json');
$path = parse_url($_SERVER['REQUEST_URI'], PHP_URL_PATH);

if ($path === '/health') {
    echo json_encode(['ok' => true, 'php' => PHP_VERSION]);
    exit;
}

$raw = file_get_contents('php://input');
$data = json_decode($raw ?: '{}', true);
if (!is_array($data)) {
    http_response_code(400);
    echo json_encode(['error' => 'invalid json']);
    exit;
}

if ($path === '/bcrypt-hash') {
    $pw = (string)($data['password'] ?? '');
    $cost = (int)($data['cost'] ?? 8);
    $hash = password_hash($pw, PASSWORD_BCRYPT, ['cost' => $cost]);
    echo json_encode(['hash' => $hash]);
    exit;
}

if ($path === '/bcrypt-verify') {
    $pw = (string)($data['password'] ?? '');
    $hash = (string)($data['hash'] ?? '');
    echo json_encode(['valid' => password_verify($pw, $hash)]);
    exit;
}

if ($path === '/hmac') {
    $key = (string)($data['key'] ?? '');
    $msg = (string)($data['msg'] ?? '');
    echo json_encode(['hex' => hash_hmac('sha256', $msg, $key)]);
    exit;
}

if ($path === '/pbkdf2') {
    $pw = (string)($data['password'] ?? '');
    $salt = (string)($data['salt'] ?? '');
    $iters = (int)($data['iterations'] ?? 1000);
    echo json_encode(['hex' => hash_pbkdf2('sha256', $pw, $salt, $iters, 64, false)]);
    exit;
}

if ($path === '/tz') {
    $zone = (string)($data['zone'] ?? 'UTC');
    $ts = (int)($data['ts'] ?? 0);
    $tz = new DateTimeZone($zone);
    $dt = (new DateTimeImmutable('@' . $ts))->setTimezone($tz);
    echo json_encode([
        'offset' => $dt->getOffset(),
        'abbr' => $dt->format('T'),
        'is_dst' => $dt->format('I') === '1',
        'iso' => $dt->format('Y-m-d\TH:i:sP'),
    ]);
    exit;
}

http_response_code(404);
echo json_encode(['error' => 'not found']);
