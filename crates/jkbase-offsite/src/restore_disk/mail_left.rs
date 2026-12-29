//! What a run about the apps' disks says of mail disks, which it leaves out.
//!
//! **It can't fail, and comes last**, when the run's exit code is settled: an app's disk must never wait for,
//! or go by, a project's mailboxes. So this is the one place where such a run asks for them.

use super::super::restore::cli::clean;
use super::choose::{self, Kind, Stands};
use jkbase_control::store::Store;
use std::io::Write;
use std::path::Path;

pub(super) fn say(out: &mut dyn Write, control: &Store, data: &Path) {
    // Nowhere left to say that this failed.
    let _ = out.write_all(text(control, data).as_bytes());
}

fn text(control: &Store, data: &Path) -> String {
    let all = match choose::standings(control, data, Kind::Mail) {
        Ok(all) => all,
        Err(e) => return unknown(&format!("any project ({})", clean(&format!("{e:#}")))),
    };
    let (mut said, mut lost, mut not_known) = (String::new(), Vec::new(), Vec::new());
    for (project, stands) in all {
        match stands {
            Ok(Stands::Lost) => lost.push(project),
            Ok(Stands::Stuck(s)) => {
                said += &format!("MAIL, with restore-disk: {}\n", s.said(&project));
            }
            Ok(Stands::Here(_) | Stands::NoCopy(_)) => {}
            Err(e) => not_known.push(format!("{project} ({})", clean(&format!("{e:#}")))),
        }
    }
    if !lost.is_empty() {
        said += &format!(
            "MAIL DISKS STILL MISSING, which this command left out: {}. Put them back: jkbase-server \
             restore-disk --mail --all.\n",
            lost.join(", ")
        );
    }
    if !not_known.is_empty() {
        said += &unknown(&not_known.join(", "));
    }
    said
}

fn unknown(of: &str) -> String {
    format!(
        "MAIL DISKS: whether one is missing couldn't be found out for {of}. That changes nothing about \
         the apps' disks. To look again: jkbase-server restore-disk --mail.\n"
    )
}
