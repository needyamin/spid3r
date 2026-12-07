<?php
static $pdo = null;
if ($pdo === null) {
    $pdo = new PDO(
        'pgsql:host=postgres;port=5432;dbname=spid3r',
        'spid3r',
        'spid3r_pass',
        [
            PDO::ATTR_PERSISTENT => true,
            PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
            PDO::ATTR_DEFAULT_FETCH_MODE => PDO::FETCH_ASSOC,
        ]
    );
}
$name = isset($_GET['name']) && $_GET['name'] !== '' ? (string)$_GET['name'] : 'precision-check';
$stmt = $pdo->prepare('SELECT id, name, amount::text AS amount, active FROM items WHERE name = ? LIMIT 1');
$stmt->execute([$name]);
$row = $stmt->fetch();
if (!$row) {
    http_response_code(404);
    header('Content-Type: application/json');
    echo json_encode(['error' => 'not_found']);
    exit;
}
$json = json_encode([
    'id' => (int)$row['id'],
    'name' => (string)$row['name'],
    'amount' => (string)$row['amount'],
    'active' => (bool)$row['active'],
    'runtime' => 'php-8.3-fpm',
]);
$gz = gzencode($json, 6);
header('Content-Type: application/json');
header('Content-Encoding: gzip');
header('Content-Length: ' . strlen($gz));
echo $gz;
