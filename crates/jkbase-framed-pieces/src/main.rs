//! `find-framed-pieces`: counts the pieces of an object store (one file per PUT or part) whose
//! content is an `aws-chunked` stream with its framing still on, as a server from before
//! `jkbase_objectstore::aws_chunked` stored it. For whoever ran one.
//!
//! ```text
//! cargo build --release -p jkbase-framed-pieces
//! find-framed-pieces --position /root/framed.json /DATA/objectstore          counts names, reads nothing
//! find-framed-pieces --read --position /root/framed.json /DATA/objectstore   goes on from that count
//! ```
//!
//! Without `ionice` or `nice`: it sets its own priority. Each run first prints how busy others keep the
//! disks, which is what to choose `--busy` by.
//!
//! It runs as root beside a live server, over files of tenants nobody trusts. So it:
//! - **only reads.** The one file it writes is its position, which can't lie in the stores;
//! - **follows no link.** Each step is one name opened from its directory's handle, on the stores'
//!   own file system. The index, `.tmp` and whatever isn't named like a piece is never opened;
//! - **tells numbers per project only:** no name, id or content, in errors neither;
//! - **stays out of the way:** see [`pace`].
//!
//! Exit codes: 0 finished, 1 failed, 2 wrong arguments, 3 the disks stayed busy, 4 the quiet window,
//! 5 a signal. After 3, 4 and 5 the same command goes on from where it was, counting or reading, if it
//! has a `--position`.
//!
//! It doesn't see pieces that are only in the slow tier. It does count those of unfinished uploads
//! and of deleted or replaced objects not removed yet: only the index, which the server has locked,
//! tells them apart.

mod disks;
mod pace;
mod position;
#[cfg(test)]
mod tests;
mod walk;

use clap::Parser;
use pace::{Host, Pace};
use position::{Form, Place, Position};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// More than a hard disk can do; only what is in memory or on faster disks goes this fast.
const MAX_RATE: u32 = 200;

#[derive(Parser)]
#[command(
    name = "find-framed-pieces",
    about = "Count stored pieces that still have their aws-chunked framing"
)]
struct Args {
    /// The server's object-store folder: `<data dir>/objectstore`, given without links in it.
    stores: PathBuf,
    /// Read the pieces. Without it they are only counted.
    #[arg(long, requires = "position")]
    read: bool,
    /// Where to keep the place and the numbers so far: outside the stores, in a folder only this
    /// user can write to.
    #[arg(long)]
    position: Option<PathBuf>,
    /// The most pieces a second. It also rests as long as it reads, whatever this says.
    #[arg(long, default_value_t = 25, value_parser = clap::value_parser!(u32).range(1..=MAX_RATE as i64))]
    rate: u32,
    /// Wait while others keep one of the stores' disks busy for more than this share of the time, in
    /// percent. Meant for hard disks; each run prints the load it finds.
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=95))]
    busy: u32,
}

/// Why it ended early.
#[derive(Debug)]
enum Stop {
    Failed(String),
    /// The last look at the disks, in percent.
    Busy(u32),
    Window,
    Signal,
}

impl Stop {
    fn code(&self) -> u8 {
        match self {
            Stop::Failed(_) => 1,
            Stop::Busy(_) => 3,
            Stop::Window => 4,
            Stop::Signal => 5,
        }
    }

    fn why(&self) -> String {
        match self {
            Stop::Failed(why) => why.clone(),
            Stop::Busy(share) => {
                format!("the disks stayed busy with others' work, {share}% of the time at last")
            }
            Stop::Window => "nothing is read between 05:45 and 06:45 UTC".into(),
            Stop::Signal => "a signal".into(),
        }
    }
}

/// `what` failed: an error's kind, never a path.
fn failed(what: &str, e: impl Into<std::io::Error>) -> Stop {
    Stop::Failed(format!("{what}: {}", e.into().kind()))
}

fn main() -> std::process::ExitCode {
    pace::stop_on_signals();
    if let Err(e) = pace::lower_priority() {
        eprintln!("can't lower its own priority: {}", e.kind());
        return 1.into();
    }
    let out = &mut std::io::stdout().lock();
    run(std::env::args_os(), &Host::this(), out).into()
}

/// The whole program; its exit code. A reader of `out` that has gone away stops nothing.
fn run<A: Into<std::ffi::OsString> + Clone>(
    args: impl IntoIterator<Item = A>,
    host: &Host,
    out: &mut dyn Write,
) -> u8 {
    let args = match Args::try_parse_from(args) {
        Ok(args) => args,
        Err(e) => {
            let _ = write!(out, "{e}");
            return e.exit_code() as u8;
        }
    };
    match search(&args, host, out) {
        Ok(()) => 0,
        Err(stop) => {
            let _ = writeln!(out, "Stopped: {}.", stop.why());
            stop.code()
        }
    }
}

fn search(args: &Args, host: &Host, out: &mut dyn Write) -> Result<(), Stop> {
    let stores = walk::open_stores(&args.stores)?;
    let place = match &args.position {
        Some(file) => Some(Place::new(file, &stores)?),
        None => None,
    };
    let saved = match &place {
        Some(place) => place.load(&args.stores)?,
        None => None,
    };
    if let Some(p) = saved.as_ref().filter(|p| p.done) {
        let _ = writeln!(
            out,
            "This pass was finished. Remove its position file for a new one."
        );
        print(p, out);
        return Ok(());
    }

    let mut pace = Pace::new(host, walk::device(&stores)?, args.rate, args.busy);
    let load = pace.load()?;
    let _ = writeln!(
        out,
        "Others keep the stores' disks ({}) busy {}% of the time now, {}% to {}% from look to look. Above {}% \
         (--busy) it waits, and stops after 10 minutes without a look below.",
        load.disks.join(", "),
        load.mean,
        load.lowest,
        load.highest,
        args.busy,
    );
    if load.mean > args.busy {
        let _ = writeln!(
            out,
            "If that is their usual load, it needs a higher --busy to finish."
        );
    }
    let _ = out.flush();

    let mut position = saved.unwrap_or_else(|| Position::new(&args.stores, (host.now)()));
    if !position.counted {
        let ended = phase(&stores, &mut pace, &mut position, place.as_ref());
        if ended.is_err() {
            let kept = match &place {
                Some(_) => "The same command goes on from there",
                None => "Without --position that is not kept",
            };
            let _ = writeln!(
                out,
                "Still counting names: {} pieces so far. {kept}.",
                position.pieces
            );
        }
        ended?;
    }
    let looked: u64 = position.projects.values().map(|c| c.looked).sum();
    let left = position.pieces.saturating_sub(looked);
    // Directories already gone through are not known: at worst they are all still to come.
    let steps = left + position.listings;
    let _ = writeln!(
        out,
        "{} pieces, counted by name alone; {left} still to read.\n\
         A piece is two small reads, its inode and its first bytes, and a third where those look framed. With \
         the directories, at most {} a second and resting as long as it reads, that takes about {} on hard \
         disks, longer if they get busy.",
        position.pieces,
        args.rate,
        span(pace.estimate(steps)),
    );
    let Some(place) = place.filter(|_| args.read) else {
        let _ = writeln!(
            out,
            "No content was read: that takes --read and --position."
        );
        return Ok(());
    };
    let _ = out.flush();

    let ended = phase(&stores, &mut pace, &mut position, Some(&place));
    print(&position, out);
    ended
}

/// Counting, or once that is done, reading, from where it was to the end or a stop; and what came of
/// it kept.
fn phase(
    stores: &OwnedFd,
    pace: &mut Pace,
    position: &mut Position,
    place: Option<&Place>,
) -> Result<(), Stop> {
    let ended = walk::go_on(stores, pace, position, place);
    match &ended {
        Ok(()) if position.counted => position.done = true,
        Ok(()) => {
            position.counted = true;
            position.at = walk::START.to_vec();
        }
        Err(_) => position.stops += 1,
    }
    // Not kept matters more than why it ended: the next run would not go on from here.
    place.map_or(Ok(()), |place| place.save(position))?;
    ended
}

fn print(p: &Position, out: &mut dyn Write) {
    let mut table = String::from("project\tpieces\tframed\tframed bytes");
    for form in Form::ALL {
        table += &format!("\t{0}\t{0}, bytes", form.name());
    }
    table += "\terrors\n";
    for (project, c) in &p.projects {
        let (n, bytes) = c.framed.iter().fold((0, 0), |a, f| (a.0 + f.0, a.1 + f.1));
        table += &format!("{project}\t{}\t{n}\t{bytes}", c.looked);
        for (n, bytes) in c.framed {
            table += &format!("\t{n}\t{bytes}");
        }
        table += &format!("\t{}\n", c.errors);
    }
    let _ = out.write_all(table.as_bytes());
    let _ = writeln!(
        out,
        "{} Begun at {} (Unix time), stopped {} times on the way. Each piece was looked at once at most, in \
         an order that has nothing to do with its age: one written since the beginning may be missing, and one \
         deleted since may be counted. A store moved to the current layout meanwhile may be missed or counted twice. Counted as well: pieces of unfinished uploads and of deleted objects not \
         removed yet. Not seen: pieces only in the slow tier.",
        if p.done {
            "One complete pass."
        } else {
            "NOT COMPLETE: the numbers so far."
        },
        p.started,
        p.stops,
    );
    let _ = out.flush();
}

fn span(d: Duration) -> String {
    let minutes = d.as_secs().div_ceil(60);
    format!("{} h {} min", minutes / 60, minutes % 60)
}
