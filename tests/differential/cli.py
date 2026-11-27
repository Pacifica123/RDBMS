"""Exercise the actual CLI on temporary files and compare its SQL results to SQLite."""
import json
from pathlib import Path
import sqlite3
import subprocess
import tempfile
import unittest


class CliTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        build = subprocess.run(
            ["cargo", "build", "--locked", "--offline", "-p", "rdbms_cli", "--message-format=json"],
            text=True, stdout=subprocess.PIPE, check=True,
        )
        artifacts = (json.loads(line) for line in build.stdout.splitlines())
        cls.binary = next(a["executable"] for a in artifacts if a.get("executable"))

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.db = Path(directory.name) / "base.db"
        self.wal = Path(str(self.db) + ".wal")

    def run_cli(self, *args, stdin=None, ok=True):
        result = subprocess.run([self.binary, self.db, *args], input=stdin or "",
                                capture_output=True, text=True, encoding="utf-8", timeout=30)
        self.assertEqual(result.returncode == 0, ok, result.stderr + result.stdout)
        return result

    def query(self, sql):
        return self.run_cli("-e", sql).stdout.splitlines()[1:]

    def test_sqlite_agrees_through_splits_mutation_and_reopen(self):
        oracle = sqlite3.connect(":memory:")
        self.addCleanup(oracle.close)
        rows = ", ".join(f"({i}, {i % 3}, 'row{i}')" for i in range(66))
        statements = [
            "CREATE TABLE t (id INT, bucket INT, note TEXT)",
            f"INSERT INTO t VALUES {rows}",
            "CREATE INDEX by_bucket ON t(bucket)",
            "CREATE INDEX by_note ON t(note)",
            "UPDATE t SET bucket=1 WHERE bucket=0",
            "UPDATE t SET note='moved' WHERE bucket=1",
            "DELETE FROM t WHERE note='row2'",
            "UPDATE t SET note=NULL WHERE bucket=2",
            "DELETE FROM t WHERE bucket=1",
            "INSERT INTO t VALUES (99, 1, 'moved'), (100, 2, 'reused')",
        ]
        for statement in statements:
            oracle.execute(statement)
            self.run_cli("-e", statement)
            sql = "SELECT id FROM t WHERE bucket=1"
            self.assertCountEqual(self.query(sql), [str(r[0]) for r in oracle.execute(sql)])
        for predicate in ["", " WHERE bucket=0", " WHERE bucket=1", " WHERE bucket=2",
                          " WHERE note='row2'", " WHERE note='moved'", " WHERE note='reused'"]:
            sql = "SELECT id, bucket FROM t" + predicate
            expected = [f"{i}\t{b}" for i, b in oracle.execute(sql)]
            self.assertCountEqual(self.query(sql), expected)
        self.run_cli("-e", "UPDATE t SET bucket=42; DELETE FROM t;")
        self.assertEqual(self.query("SELECT * FROM t"), [])

    def test_staged_statement_fails_atomically(self):
        self.run_cli("-e", "CREATE TABLE t (id INT, note TEXT); CREATE INDEX ix ON t(note);")
        self.run_cli("-e", "INSERT INTO t VALUES (1,'ok'), ('bad','wrong');", ok=False)
        self.assertEqual(self.query("SELECT * FROM t WHERE note='ok'"), [])
        # A column update fits on its own heap page, but a combined index node cannot fit.
        self.run_cli("-e", "INSERT INTO t VALUES (1,'a'), (2,'b'), (3,'c')")
        self.run_cli("-e", "UPDATE t SET note='" + "x" * 2500 + "';", ok=False)
        self.assertCountEqual(self.query("SELECT note FROM t"), ["a", "b", "c"])
        self.assertEqual(self.query("SELECT id FROM t WHERE note='b'"), ["2"])

    def test_cli_input_modes_and_output(self):
        script = self.db.parent / "ввод.sql"
        script.write_text("-- comment ;\nCREATE TABLE t (id INT, note TEXT);\n"
                          "INSERT INTO t VALUES (1,'кот; ''рысь'' --'),\n(2,NULL);", encoding="utf-8")
        self.assertEqual(self.run_cli("-f", script).stdout.splitlines(), ["OK 0", "OK 2"])
        output = self.run_cli(stdin=".tables\n.schema\nSELECT note FROM t;\n.quit\n").stdout
        self.assertEqual(output.splitlines(), ["t", "CREATE TABLE t (id INT, note TEXT);", "note",
                                              "кот; 'рысь' --", r"\N"])
        self.run_cli("-e", "INSERT INTO t VALUES ('bad', NULL); DELETE FROM t;", ok=False)
        self.assertEqual(self.query("SELECT id FROM t"), ["1", "2"])

    def test_committed_wal_only_and_invalid_tail(self):
        self.run_cli("-e", "CREATE TABLE t (id INT); CREATE INDEX ix ON t(id); INSERT INTO t VALUES (7)")
        self.db.unlink()  # Simulate loss of data pages after durable WAL.
        self.assertEqual(self.query("SELECT * FROM t WHERE id=7"), ["7"])
        before = self.db.read_bytes()
        with self.wal.open("ab") as wal:
            wal.write(b"partial record")
        broken = self.wal.read_bytes()
        self.run_cli("-e", "INSERT INTO t VALUES (8)", ok=False)
        self.assertEqual(self.wal.read_bytes(), broken)
        self.assertEqual(self.db.read_bytes(), before)

    def test_busy_lock_and_missing_wal(self):
        self.run_cli("-e", "CREATE TABLE t (id INT)")
        with subprocess.Popen([self.binary, self.db], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True, encoding="utf-8") as owner:
            try:
                owner.stdin.write("INSERT INTO t VALUES (1);\n")
                owner.stdin.flush()
                self.assertEqual(owner.stdout.readline().strip(), "OK 1")
                result = self.run_cli("-e", "INSERT INTO t VALUES (2)", ok=False)
                self.assertIn("lock", result.stderr)
            finally:
                owner.stdin.close()
                owner.wait(timeout=10)
        alternate = self.db.parent / "original.wal"
        self.wal.rename(alternate)
        self.run_cli("-e", "SELECT * FROM t", ok=False)
        self.assertFalse(self.wal.exists())
        self.assertEqual(self.run_cli("--wal", alternate, "-e", "SELECT * FROM t").stdout, "id\n1\n")

    def test_batch_wal_cost_and_read_only_reopen(self):
        self.run_cli("-e", "CREATE TABLE t (id INT)")
        initial = self.wal.stat().st_size
        values = [f"({i})" for i in range(32)]
        self.run_cli("-e", "INSERT INTO t VALUES " + ",".join(values))
        batch_size = self.wal.stat().st_size
        self.assertEqual(len(self.query("SELECT * FROM t")), len(values))
        self.assertEqual(self.wal.stat().st_size, batch_size)
        self.run_cli("-e", ";".join("INSERT INTO t VALUES " + row for row in values))
        self.assertLess(batch_size - initial, self.wal.stat().st_size - batch_size)


if __name__ == "__main__":
    unittest.main()
