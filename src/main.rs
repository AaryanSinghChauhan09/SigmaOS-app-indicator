#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! sigmaos-app-indicator — manage tray/app indicators.
//!
//! Commands:
//!   add <id> <name> <icon> <command...>
//!   remove <id>
//!   list
//!   start <id>          spawn the indicator's backing command
//!   stop <id>           SIGTERM the backing process
//!   status [id]         show running state
//!   icon <name>         resolve an icon name to a path
//!
//! Config: $XDG_CONFIG_HOME/sigmaos/app-indicators.conf
//! Pidfiles: $XDG_STATE_HOME/sigmaos/indicators/<id>.pid
//! Overrides: --config PATH --state-dir PATH

use std::process::ExitCode;

use app_indicator::{Indicator, IndicatorManager};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-app-indicator: {msg}");
    ExitCode::FAILURE
}

const USAGE: &str = "usage: sigmaos-app-indicator [--config PATH] [--state-dir PATH] <command>\n\
         \n\
         commands:\n\
         \x20 add <id> <name> <icon> <command...>\n\
         \x20 remove <id>\n\
         \x20 list\n\
         \x20 start <id>\n\
         \x20 stop <id>\n\
         \x20 status [id]\n\
         \x20 icon <name>";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn help() -> ! {
    println!("{USAGE}");
    std::process::exit(0);
}

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        help();
    }
    let mut mgr = IndicatorManager::new();
    if let Some(pos) = args.iter().position(|a| a == "--config") {
        match args.get(pos + 1) {
            Some(p) => {
                mgr = IndicatorManager::at_paths(p, mgr.state_dir().to_path_buf());
            }
            None => return fail("--config requires a path"),
        }
        args.drain(pos..=pos + 1);
    }
    if let Some(pos) = args.iter().position(|a| a == "--state-dir") {
        match args.get(pos + 1) {
            Some(p) => {
                mgr = IndicatorManager::at_paths(mgr.config_path().to_path_buf(), p);
            }
            None => return fail("--state-dir requires a path"),
        }
        args.drain(pos..=pos + 1);
    }
    if let Err(e) = mgr.load() {
        return fail(format!("cannot load {}: {e}", mgr.config_path().display()));
    }
    let Some(cmd) = args.first().map(String::as_str) else {
        usage()
    };
    let rest = &args[1..];

    match cmd {
        "add" => {
            let (Some(id), Some(name), Some(icon)) = (rest.first(), rest.get(1), rest.get(2))
            else {
                usage()
            };
            if rest.len() < 4 {
                usage();
            }
            let command = rest[3..].join(" ");
            if let Err(e) = mgr.add(Indicator {
                id: id.clone(),
                name: name.clone(),
                icon: icon.clone(),
                command,
            }) {
                return fail(e);
            }
            if let Err(e) = mgr.save() {
                return fail(format!("cannot save: {e}"));
            }
            ExitCode::SUCCESS
        }
        "remove" => {
            let Some(id) = rest.first() else { usage() };
            if let Err(e) = mgr.remove(id) {
                return fail(e);
            }
            if let Err(e) = mgr.save() {
                return fail(format!("cannot save: {e}"));
            }
            ExitCode::SUCCESS
        }
        "list" => {
            for ind in mgr.iter() {
                println!("{}\t{}\t{}\t{}", ind.id, ind.name, ind.icon, ind.command);
            }
            ExitCode::SUCCESS
        }
        "start" => {
            let Some(id) = rest.first() else { usage() };
            match mgr.start(id) {
                Ok(pid) => {
                    println!("{id}: started pid {pid}");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "stop" => {
            let Some(id) = rest.first() else { usage() };
            match mgr.stop(id) {
                Ok(()) => {
                    println!("{id}: stopped");
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "status" => {
            if let Some(id) = rest.first() {
                if mgr.get(id).is_none() {
                    return fail(format!("unknown indicator {id}"));
                }
                match mgr.state(id) {
                    app_indicator::IndicatorState::Running { pid } => {
                        println!("{id}: running (pid {pid})");
                        ExitCode::SUCCESS
                    }
                    app_indicator::IndicatorState::Stopped => {
                        println!("{id}: stopped");
                        ExitCode::SUCCESS
                    }
                }
            } else {
                for ind in mgr.iter() {
                    match mgr.state(&ind.id) {
                        app_indicator::IndicatorState::Running { pid } => {
                            println!("{}\trunning\t{}", ind.id, pid)
                        }
                        app_indicator::IndicatorState::Stopped => {
                            println!("{}\tstopped", ind.id)
                        }
                    }
                }
                ExitCode::SUCCESS
            }
        }
        "icon" => {
            let Some(name) = rest.first() else { usage() };
            match mgr.resolve_icon(name) {
                Some(p) => {
                    println!("{}", p.display());
                    ExitCode::SUCCESS
                }
                None => fail(format!("icon {name} not found")),
            }
        }
        _ => usage(),
    }
}
