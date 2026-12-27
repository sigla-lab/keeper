//! Pairs the first phone. The exchange is described in `protocol/pairing.md`.

use std::error::Error;
use std::io::{self, IsTerminal, Write};
use std::thread;

use keeper_channel::local::Pairing;
use keeper_protocol::sigla::keeper::local::v1::{
    InviteOpened, PairingClaimed, PairingOutcome, pairing_event::Event,
};
use qrcodegen::{QrCode, QrCodeEcc};
use rustix::termios::{QueueSelector, tcflush};
use tokio::sync::oneshot;

use crate::daemon::Data;

/// Shows a code that pairs a phone with the Keeper that runs.
///
/// Scan it with the app within five minutes, compare the number that both show, and
/// confirm. This works once: after that, only a paired phone can loosen anything.
#[derive(clap::Args)]
pub struct Arguments {
    #[command(flatten)]
    data: Data,
}

impl Arguments {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        // Whoever sees the code can answer it, so it must not end up in a file.
        if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
            return Err("this shows a secret and asks a question; run it in a terminal".into());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let pairing = Pairing::open(&self.data.socket()).await?;
            loop {
                match pairing.next().await? {
                    Event::Opened(opened) => print!("{}", invitation(&opened)?),
                    Event::Claimed(claimed) => {
                        // What was typed before the question is no answer to it.
                        tcflush(io::stdin(), QueueSelector::IFlush)?;
                        print!("{}", question(&claimed));
                        io::stdout().flush()?;
                        tokio::select! {
                            is_same = yes() => pairing.answer(is_same).await?,
                            event = pairing.next() => {
                                println!();
                                return end(event?);
                            }
                        }
                    }
                    ended @ Event::Ended(_) => return end(ended),
                }
            }
        })
    }
}

fn end(event: Event) -> Result<(), Box<dyn Error>> {
    let outcome = match event {
        Event::Ended(ended) => ended.outcome(),
        _ => PairingOutcome::Unspecified,
    };
    let reason = match outcome {
        PairingOutcome::Paired => {
            println!(
                "Paired. The phone can now approve Keeper's agent for the account; until then, \
                 Keeper cannot trade."
            );
            return Ok(());
        }
        PairingOutcome::Expired => "the code has expired; run this again for a new one",
        PairingOutcome::Declined => "not paired; run this again for a new code",
        PairingOutcome::Replaced => "there is a newer code on another screen",
        PairingOutcome::AlreadyPaired => {
            "this Keeper has been paired before. Another first phone takes a reset"
        }
        PairingOutcome::UnsupportedVersion | PairingOutcome::Unspecified => {
            "the keeperd that runs is of another version; restart it"
        }
        PairingOutcome::Failed => "keeperd could not make a code",
    };
    Err(reason.into())
}

fn invitation(opened: &InviteOpened) -> Result<String, Box<dyn Error>> {
    let code = &opened.code_text;
    let minutes = opened.claim_within_ms / 60_000;
    Ok(format!(
        "{}\nScan this with the Sigla app within {minutes} minutes. Show it to nobody.\n\
         If it cannot be scanned, copy this text to the phone:\n\n{code}\n\n",
        picture(&QrCode::encode_text(code, QrCodeEcc::Medium)?)
    ))
}

fn question(claimed: &PairingClaimed) -> String {
    let (label, code) = (&claimed.device_label, &claimed.verification_code);
    let (first, second) = code.split_at_checked(3).unwrap_or((code, ""));
    format!(
        "A phone wants to pair. It calls itself: {label}\n{first} {second}\n\
         Does the phone show the same number? [y/N] "
    )
}

/// Two rows of the code in each line, black on white whatever the colors of the
/// terminal are.
fn picture(code: &QrCode) -> String {
    const MARGIN: i32 = 4;
    let end = code.size() + MARGIN;
    let mut out = String::new();
    for y in (-MARGIN..end).step_by(2) {
        out += "\x1b[38;5;16;48;5;231m";
        for x in -MARGIN..end {
            out.push(match (code.get_module(x, y), code.get_module(x, y + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out += "\x1b[0m\n";
    }
    out
}

/// Reads the answer of the user. Anything but a clear yes is a no.
async fn yes() -> bool {
    let (answer, answered) = oneshot::channel();
    // A thread of its own, because nothing can stop it: the program must be able to
    // end while it waits.
    thread::spawn(move || {
        let mut line = String::new();
        let is_read = io::stdin().read_line(&mut line).is_ok();
        let _ = answer.send(is_read && is_yes(&line));
    });
    answered.await.unwrap_or(false)
}

fn is_yes(line: &str) -> bool {
    ["y", "yes"].contains(&line.trim().to_ascii_lowercase().as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one in the vectors.
    const CODE: &str = "SIGLA-KEEPER-PAIR.BAAREIHHKFUNRCDPT4D5BJHWUMJAZGFPBOOSY23FZPOHXOP3KBK73T4454NCA23IKDJMXMHELC6LLXSWJOR7GJFJNUL3RQQJGIUTNW2XN3JRWA47EDQP7KH5VI2A";

    #[test]
    fn the_picture_is_the_code() {
        let code = QrCode::encode_text(CODE, QrCodeEcc::Medium).unwrap();
        // All characters are in the alphanumeric set, which keeps it small.
        assert_eq!(code.version().value(), 6);
        let picture = picture(&code);
        let rows: Vec<Vec<char>> = picture
            .lines()
            .map(|line| {
                let line = line.strip_prefix("\x1b[38;5;16;48;5;231m").unwrap();
                line.strip_suffix("\x1b[0m").unwrap().chars().collect()
            })
            .collect();
        let width = usize::try_from(code.size()).unwrap() + 8;
        assert_eq!(rows.len(), width.div_ceil(2));
        for (y, row) in rows.iter().enumerate() {
            assert_eq!(row.len(), width);
            for (x, shown) in row.iter().enumerate() {
                let (x, y) = (
                    i32::try_from(x).unwrap() - 4,
                    i32::try_from(y).unwrap() * 2 - 4,
                );
                assert_eq!("█▀".contains(*shown), code.get_module(x, y));
                assert_eq!("█▄".contains(*shown), code.get_module(x, y + 1));
            }
        }
        let opened = InviteOpened {
            code_text: CODE.into(),
            claim_within_ms: 300_000,
        };
        let text = invitation(&opened).unwrap();
        assert!(text.contains("within 5 minutes") && text.contains(CODE));
    }

    #[test]
    fn the_question_is_that_of_the_protocol() {
        let claimed = PairingClaimed {
            device_label: "iPhone".into(),
            verification_code: "482913".into(),
            confirm_within_ms: 120_000,
        };
        assert_eq!(
            question(&claimed),
            "A phone wants to pair. It calls itself: iPhone\n482 913\n\
             Does the phone show the same number? [y/N] "
        );
        for yes in ["y\n", "Y\n", "yes\r\n"] {
            assert!(is_yes(yes));
        }
        for no in ["", "\n", "n\n", "yy\n", "482913\n"] {
            assert!(!is_yes(no));
        }
    }
}
