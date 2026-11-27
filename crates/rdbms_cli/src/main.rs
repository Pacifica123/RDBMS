//! Local SQL shell and batch runner for the embedded RDBMS.

use rdbms_core::{DbError, DbResult, ExecResult, Value};
use rdbms_sql::SqlSession;
use rdbms_tx::open_transactional_store;
use rdbms_vfs::{StdVfs, StdVfsFile};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Cursor, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const HELP: &str = "rdbms_cli DATABASE [--wal FILE] [-e SQL | -f SCRIPT]
Without -e/-f, read SQL from stdin. On a terminal, end each command with ';'.
Default WAL: DATABASE.wal. For an existing database supply its original WAL.
Shell commands on separate lines: .tables  .schema  .stats  .help  .quit";

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn resolved(path: &Path) -> io::Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(path) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let meta = fs::metadata(&path)?;
                if meta.is_file() && meta.nlink() != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "use a database file with one hard link",
                    ));
                }
            }
            Ok(path)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A dangling symlink could redirect a newly created database outside the lock.
            if fs::symlink_metadata(path).is_ok() {
                return Err(e);
            }
            let name = path.file_name().ok_or(e)?;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Ok(fs::canonicalize(parent)?.join(name))
        }
        Err(e) => Err(e),
    }
}

struct Lock(PathBuf);
impl Lock {
    fn acquire(path: &Path) -> DbResult<Self> {
        let lock_path = append_suffix(path, ".rdbms-lock");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    DbError::Retryable(format!(
                        "lock exists: {} (see README for stale locks)",
                        lock_path.display()
                    ))
                } else {
                    e.into()
                }
            })?;
        let lock = Self(lock_path);
        writeln!(file, "{}", std::process::id())?;
        Ok(lock)
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

enum Input {
    Stdin,
    Sql(String),
    Script(PathBuf),
}

fn run() -> DbResult<()> {
    let mut args = std::env::args_os().skip(1);
    let Some(db) = args.next() else {
        return Err(DbError::User(HELP.into()));
    };
    if db == "--help" || db == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    if db == "--version" {
        println!("{}", include_str!("../../../VERSION").trim());
        return Ok(());
    }
    let db = resolved(Path::new(&db))?;
    let mut wal_arg = None;
    let mut input = Input::Stdin;
    while let Some(arg) = args.next() {
        let value = args.next().ok_or_else(|| DbError::User(HELP.into()))?;
        match arg.to_str() {
            Some("--wal") if wal_arg.is_none() => wal_arg = Some(PathBuf::from(value)),
            Some("-e" | "--execute") if matches!(input, Input::Stdin) => {
                input = Input::Sql(
                    value
                        .into_string()
                        .map_err(|_| DbError::User("expected UTF-8 SQL".into()))?,
                );
            }
            Some("-f" | "--file") if matches!(input, Input::Stdin) => {
                input = Input::Script(value.into())
            }
            _ => return Err(DbError::User(HELP.into())),
        }
    }
    let wal = resolved(&wal_arg.unwrap_or_else(|| append_suffix(&db, ".wal")))?;
    if db == wal
        || [&db, &wal].iter().any(|p| {
            p.to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".rdbms-lock")
        })
    {
        return Err(DbError::User(
            "data, WAL and lock paths must be distinct".into(),
        ));
    }
    let terminal = matches!(input, Input::Stdin) && io::stdin().is_terminal();
    let reader: Box<dyn BufRead> = match input {
        Input::Sql(sql) => Box::new(Cursor::new(sql)),
        Input::Script(path) => Box::new(BufReader::new(File::open(path)?)),
        Input::Stdin => Box::new(BufReader::new(io::stdin())),
    };
    let _data_lock = Lock::acquire(&db)?;
    let _wal_lock = Lock::acquire(&wal)?;
    if db.is_file() && fs::metadata(&db)?.len() > 0 && !wal.try_exists()? {
        return Err(DbError::User(format!(
            "missing WAL {} for existing database; use --wal with its original journal",
            wal.display()
        )));
    }
    let store = open_transactional_store(&StdVfs::new(), &db, &wal)?;
    let mut session = SqlSession::new(store);
    if terminal {
        eprintln!(
            "RDBMS {}  (.help for commands)",
            include_str!("../../../VERSION").trim()
        );
    }
    shell(
        reader,
        &mut io::stdout().lock(),
        terminal,
        &mut session,
        &db,
        &wal,
    )
}

fn print_result(out: &mut impl Write, result: ExecResult) -> io::Result<()> {
    match result {
        ExecResult::StatementComplete { rows_affected } => writeln!(out, "OK {rows_affected}"),
        ExecResult::Explain { plan } => writeln!(out, "{plan}"),
        ExecResult::Query { columns, rows } => {
            writeln!(
                out,
                "{}",
                columns
                    .into_iter()
                    .map(|c| c.name)
                    .collect::<Vec<_>>()
                    .join("\t")
            )?;
            for row in rows {
                for (i, value) in row.into_iter().enumerate() {
                    if i > 0 {
                        write!(out, "\t")?;
                    }
                    match value {
                        Value::Null => write!(out, "\\N")?,
                        Value::Text(s) => write!(
                            out,
                            "{}",
                            s.replace('\\', "\\\\")
                                .replace('\t', "\\t")
                                .replace('\n', "\\n")
                                .replace('\r', "\\r")
                        )?,
                        Value::Integer(n) => write!(out, "{n}")?,
                        Value::Double(n) => write!(out, "{n}")?,
                    }
                }
                writeln!(out)?;
            }
            Ok(())
        }
    }
}

fn shell(
    mut reader: impl BufRead,
    out: &mut impl Write,
    terminal: bool,
    session: &mut SqlSession<StdVfsFile>,
    db: &Path,
    wal: &Path,
) -> DbResult<()> {
    let mut sql = String::new();
    let mut quoted = false;
    let mut line = String::new();
    loop {
        if terminal {
            eprint!(
                "{}",
                if sql.trim().is_empty() {
                    "sql> "
                } else {
                    "...> "
                }
            );
            io::stderr().flush()?;
        }
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            if !sql.trim().is_empty() {
                print_result(out, session.execute(&sql, &[])?)?;
            }
            return Ok(());
        }
        if sql.trim().is_empty() && line.trim_start().starts_with('.') {
            match line.trim() {
                ".quit" | ".exit" => return Ok(()),
                ".help" => writeln!(out, "{HELP}")?,
                ".stats" => writeln!(
                    out,
                    "data_bytes\t{}\nwal_bytes\t{}",
                    fs::metadata(db)?.len(),
                    fs::metadata(wal)?.len()
                )?,
                ".tables" | ".schema" => {
                    for r in session.store().catalog().relations() {
                        if r.is_heap_table() {
                            if line.trim() == ".tables" {
                                writeln!(out, "{}", r.name)?;
                            } else {
                                let cols: Vec<_> = r
                                    .columns
                                    .iter()
                                    .map(|c| format!("{} {}", c.name, c.type_name))
                                    .collect();
                                writeln!(out, "CREATE TABLE {} ({});", r.name, cols.join(", "))?;
                            }
                        } else if line.trim() == ".schema" {
                            if let Some(idx) = r.index_storage() {
                                let table = session
                                    .store()
                                    .catalog()
                                    .relation_by_id(idx.table_id())
                                    .ok_or_else(|| {
                                        DbError::Corruption("index refers to missing table".into())
                                    })?;
                                writeln!(
                                    out,
                                    "CREATE INDEX {} ON {}({});",
                                    r.name,
                                    table.name,
                                    idx.column_name()
                                )?;
                            }
                        }
                    }
                }
                other if terminal => eprintln!("unknown shell command: {other}"),
                other => return Err(DbError::User(format!("unknown shell command: {other}"))),
            }
            continue;
        }
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '-' if !quoted && chars.peek() == Some(&'-') => {
                    sql.push('\n');
                    break;
                }
                '\'' => {
                    sql.push(ch);
                    if quoted && chars.peek() == Some(&'\'') {
                        chars.next();
                        sql.push(ch);
                    } else {
                        quoted = !quoted;
                    }
                }
                ';' if !quoted => {
                    if !sql.trim().is_empty() {
                        match session.execute(&sql, &[]) {
                            Ok(result) => print_result(out, result)?,
                            Err(e @ (DbError::User(_) | DbError::Extension(_))) if terminal => {
                                eprintln!("{e}")
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    sql.clear();
                }
                _ => sql.push(ch),
            }
        }
        if !quoted && sql.trim().is_empty() {
            sql.clear();
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
