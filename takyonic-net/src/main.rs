//! Zero-dependency `takyonic` command-line server and REPL.

use std::io::{self, BufRead, Write};
use std::thread;
use std::time::Duration;

use takyonic_net::embedded::Takyonic;
use takyonic_net::error::{NetError, Result};
use takyonic_net::pgwire::{AuthConfig, PgConfig, PgServer};
use takyonic_net::server::{Server, ServerConfig};
use takyonic_query::QueryResult;

struct Options {
    data_dir: String,
    listen: Option<String>,
    pg_listen: Option<String>,
    exec: Option<String>,
    backup: Option<String>,
    restore: Option<String>,
    auth: String,
    password: Option<String>,
    password_env: Option<String>,
}

fn parse_args() -> Result<Options> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut options = Options {
        data_dir: "./takyonic-data".to_owned(),
        listen: None,
        pg_listen: None,
        exec: None,
        backup: None,
        restore: None,
        auth: "trust".to_owned(),
        password: None,
        password_env: None,
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--data-dir" => {
                index += 1;
                options.data_dir = args.get(index).cloned().unwrap_or_default();
            }
            "--listen" => {
                index += 1;
                options.listen = args.get(index).cloned();
            }
            "--pg-listen" => {
                index += 1;
                options.pg_listen = args.get(index).cloned();
            }
            "--exec" => {
                index += 1;
                options.exec = args.get(index).cloned();
            }
            "--backup" => {
                index += 1;
                options.backup =
                    Some(args.get(index).cloned().ok_or_else(|| NetError::Protocol {
                        message: "--backup requires a path".to_owned(),
                    })?);
            }
            "--restore" => {
                index += 1;
                options.restore =
                    Some(args.get(index).cloned().ok_or_else(|| NetError::Protocol {
                        message: "--restore requires a path".to_owned(),
                    })?);
            }
            "--auth" => {
                index += 1;
                options.auth = args.get(index).cloned().ok_or_else(|| NetError::Protocol {
                    message: "--auth requires trust or scram-sha-256".to_owned(),
                })?;
            }
            "--password" => {
                index += 1;
                options.password =
                    Some(args.get(index).cloned().ok_or_else(|| NetError::Protocol {
                        message: "--password requires a value".to_owned(),
                    })?);
            }
            "--password-env" => {
                index += 1;
                options.password_env =
                    Some(args.get(index).cloned().ok_or_else(|| NetError::Protocol {
                        message: "--password-env requires an environment variable name".to_owned(),
                    })?);
            }
            "--help" | "-h" => {
                println!(
                    "takyonic {version} — Takyonic server, REPL, and backup CLI\n\
                     \n\
                     Usage:\n\
                       takyonic [OPTIONS]\n\
                     \n\
                     Options:\n\
                       --data-dir DIR    Database directory (default: ./takyonic-data)\n\
                       --listen ADDR     Binary TKYN server address (e.g. 127.0.0.1:7080)\n\
                       --pg-listen ADDR  PostgreSQL wire address (e.g. 127.0.0.1:7081)\n\
                       --exec SQL        Execute one TQL statement and exit\n\
                       --backup PATH     Export a TKSNAPV1 snapshot to PATH\n\
                       --restore PATH    Install a TKSNAPV1 snapshot from PATH\n\
                       --auth MODE       trust (default) or scram-sha-256\n\
                        --password SECRET Bootstrap password for user postgres\n\
                        --password-env VAR Read the bootstrap password from VAR\n\
                        -V, --version     Print the version and exit\n\
                       -h, --help        Show this help and exit\n\
                     \n\
                     Examples:\n\
                       takyonic --data-dir ./data --exec 'SELECT 1'\n\
                       takyonic --data-dir ./data --listen 127.0.0.1:7080 --pg-listen 127.0.0.1:7081\n\
                       takyonic --data-dir ./data --backup ./backup.tksnap",
                    version = env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("takyonic {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => {
                eprintln!("unknown option: {other}");
                std::process::exit(2);
            }
        }
        index += 1;
    }
    Ok(options)
}

fn print_result(result: &QueryResult) {
    match result {
        QueryResult::Rows { columns, rows } => {
            println!("{}", columns.join("\t"));
            for row in rows {
                println!(
                    "{}",
                    row.iter()
                        .map(|value| format!("{value:?}"))
                        .collect::<Vec<_>>()
                        .join("\t")
                );
            }
            println!("({} rows)", rows.len());
        }
        QueryResult::Affected(count) => println!("affected {count}"),
        QueryResult::Message(message) => println!("{message}"),
    }
}

fn repl(db: &Takyonic) -> Result<()> {
    let stdin = io::stdin();
    println!("Takyonic REPL. Type 'exit' or 'quit' to leave.");
    loop {
        print!("takyonic> ");
        io::stdout().flush()?;
        let mut line = String::new();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let sql = line.trim();
        if sql.is_empty() {
            continue;
        }
        if sql.eq_ignore_ascii_case("exit") || sql.eq_ignore_ascii_case("quit") {
            break;
        }
        match db.execute(sql) {
            Ok(result) => print_result(&result),
            Err(error) => eprintln!("error: {error}"),
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let options = parse_args()?;
    let mut db = Takyonic::open(&options.data_dir)?;

    if let Some(path) = &options.restore {
        let result = db.restore_from(path)?;
        println!("restored backup from {path}");
        print_result(&result);
    }
    if let Some(path) = &options.backup {
        let result = db.backup_to(path)?;
        println!("backup written to {path}");
        print_result(&result);
    }

    let mut server = match options.listen {
        Some(address) => {
            let config = ServerConfig {
                address,
                ..ServerConfig::default()
            };
            let mut server = Server::bind(config, db.clone())?;
            let bound = server.address()?;
            server.start()?;
            println!("binary protocol listening on {bound}");
            Some(server)
        }
        None => None,
    };

    let auth = if options.auth.eq_ignore_ascii_case("scram-sha-256") {
        let password = match (&options.password, &options.password_env) {
            (Some(secret), _) => Some(secret.clone()),
            (None, Some(variable)) => {
                Some(std::env::var(variable).map_err(|_| NetError::Protocol {
                    message: format!("environment variable {variable} is not set"),
                })?)
            }
            (None, None) => None,
        };
        AuthConfig::scram(password)
    } else if options.auth.eq_ignore_ascii_case("trust") {
        AuthConfig::trust()
    } else {
        return Err(NetError::Protocol {
            message: format!("invalid --auth mode: {}", options.auth),
        });
    };
    let mut pg_server = match options.pg_listen {
        Some(address) => {
            let config = PgConfig {
                address,
                ..PgConfig::default()
            };
            let mut server = PgServer::bind(config, db.clone())?.with_auth(auth);
            let bound = server.address()?;
            server.start()?;
            println!("postgresql wire listening on {bound}");
            Some(server)
        }
        None => None,
    };

    if let Some(sql) = options.exec {
        let result = db.execute(&sql)?;
        print_result(&result);
    } else {
        repl(&db)?;
    }

    if let Some(server) = server.as_mut() {
        server.shutdown();
        server.join()?;
    }
    if let Some(server) = pg_server.as_mut() {
        server.shutdown();
        server.join()?;
    }
    db.close()?;
    thread::sleep(Duration::from_millis(0));
    Ok(())
}
