-- Spid3r Stdlib Real-Server Lab: MySQL 8.4 / MariaDB 11 initialization
CREATE DATABASE IF NOT EXISTS spid3r;
USE spid3r;

CREATE TABLE IF NOT EXISTS items (
    id INT AUTO_INCREMENT PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    amount DECIMAL(20, 4) NOT NULL,
    active TINYINT(1) NOT NULL DEFAULT 1
);

INSERT INTO items (name, amount, active) VALUES ('baseline-item', 9876543210.1234, 1);
