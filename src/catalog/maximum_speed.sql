-- Keep Background (0) and Fast (1) and allow Maximum (2).
ALTER TABLE settings RENAME COLUMN fast_hashing TO hash_speed;

PRAGMA user_version = 11;
