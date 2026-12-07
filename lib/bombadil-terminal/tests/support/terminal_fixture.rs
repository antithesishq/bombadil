//! A small console program for the terminal integration tests. Its output
//! does not depend on a POSIX shell or utilities, so the same scenarios
//! run on Unix and Windows (through ConPTY).

use std::io::{self, Read, Write};
use std::thread;
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let scenario = args.next().expect("missing scenario");
    let mut stdout = io::stdout().lock();
    match scenario.as_str() {
        "ready" => write(&mut stdout, b"ready\n"),
        "yes" => {
            let line = b"y\r\n";
            loop {
                stdout.write_all(line).unwrap();
                stdout.flush().unwrap();
                thread::sleep(Duration::from_millis(5));
            }
        }
        "colored" => {
            for (color, text) in [
                ("31", "red hot \u{2764}\u{fe0f} chili peppers"),
                ("32", "grant \u{7dd1} green"),
                (
                    "33",
                    "yellow submarine \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}",
                ),
                ("34", "kind of blue \u{1f60e}"),
            ] {
                write(
                    &mut stdout,
                    format!("\x1b[{color}m{text}\x1b[0m").as_bytes(),
                );
                thread::sleep(Duration::from_millis(5));
            }
            write(&mut stdout, b"\r\n");
        }
        "cursor" => {
            write(&mut stdout, b"abc\x1b[2;5H\x1b[3 q\x1b]12;#010203\x07")
        }
        "wide" => {
            let mut out = vec![b'x'; 79];
            out.extend_from_slice("\u{1f60e}\r\n".as_bytes());
            write(&mut stdout, &out);
        }
        "mid-escape" => {
            write(&mut stdout, b"abc\x1b[3");
            thread::sleep(Duration::from_secs(10));
        }
        "synchronized" => {
            write(&mut stdout, b"READY");
            wait_for_enter();
            write(
                &mut stdout,
                b"\x1b[H\x1b[2J\x1b[?2026hPART\rFINAL\x1b[?2026l",
            );
        }
        "final-output" => {
            write(&mut stdout, b"\x1b[?25l\x1b[?2026hFRAME\x1b[?2026l");
            thread::sleep(Duration::from_millis(200));
            write(&mut stdout, b"\x1b[?25h");
        }
        "exit-code" => {
            let code: i32 = args
                .next()
                .unwrap_or_else(|| "0".to_string())
                .parse()
                .unwrap();
            write(&mut stdout, format!("exiting {code}\r\n").as_bytes());
            std::process::exit(code);
        }
        other => panic!("unknown scenario: {other}"),
    }
}

fn write(stdout: &mut impl Write, bytes: &[u8]) {
    stdout.write_all(bytes).unwrap();
    stdout.flush().unwrap();
}

fn wait_for_enter() {
    let stdin = io::stdin();
    let mut stdin = stdin.lock();
    let mut byte = [0; 1];
    loop {
        match stdin.read(&mut byte) {
            Ok(0) => return,
            Ok(_) if byte[0] == b'\r' || byte[0] == b'\n' => return,
            Ok(_) => {}
            Err(error) => panic!("reading input: {error}"),
        }
    }
}
