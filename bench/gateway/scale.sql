CREATE TABLE IF NOT EXISTS appdb.bench_digits (d INT PRIMARY KEY);
INSERT IGNORE INTO appdb.bench_digits VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
INSERT INTO appdb.users (id, username, password, role, name, email, is_active, balance)
  SELECT 100 + n, CONCAT('u', n), 'x', 'author', CONCAT('User ', n), CONCAT('u', n, '@example.com'), 1, n % 500
  FROM (SELECT a.d + 10*b.d + 100*c.d AS n FROM appdb.bench_digits a, appdb.bench_digits b, appdb.bench_digits c) x;
INSERT INTO appdb.posts (id, author_id, title, body, published, views, rating, published_on)
  SELECT 1000 + n, 100 + n % 1000, CONCAT('Post ', n), REPEAT('lorem ipsum ', 10), n % 2, n % 5000, (n % 50) / 10, DATE_ADD('2025-01-01', INTERVAL n % 700 DAY)
  FROM (SELECT a.d + 10*b.d + 100*c.d + 1000*e.d + 10000*f.d AS n FROM appdb.bench_digits a, appdb.bench_digits b, appdb.bench_digits c, appdb.bench_digits e, appdb.bench_digits f) x;
INSERT INTO appdb.comments (post_id, user_id, body)
  SELECT 1000 + (n % 100000), 100 + n % 1000, CONCAT('Comment ', n)
  FROM (SELECT a.d + 10*b.d + 100*c.d + 1000*e.d + 10000*f.d + 100000*g.d AS n FROM appdb.bench_digits a, appdb.bench_digits b, appdb.bench_digits c, appdb.bench_digits e, appdb.bench_digits f, appdb.bench_digits g WHERE g.d < 3) x;
DROP TABLE appdb.bench_digits;
ANALYZE TABLE appdb.users, appdb.posts, appdb.comments;
SELECT (SELECT COUNT(*) FROM appdb.users) users, (SELECT COUNT(*) FROM appdb.posts) posts, (SELECT COUNT(*) FROM appdb.comments) comments;
