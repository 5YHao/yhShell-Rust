//! Binary stdin/stdout adapter used only by the independent zmodem.js tests.
//! cargo build --bin zmodem-peer
#[path = "../zmodem.rs"]
mod zmodem;
use std::{
    io::{Read, Write},
    path::PathBuf,
    thread,
};
fn main() {
    if let Err(e) = run() {
        eprintln!("ZMODEM peer: {e}");
        std::process::exit(1);
    }
}
fn run() -> Result<(), String> {
    let args = std::env::args().collect::<Vec<_>>();
    let mode = args
        .get(1)
        .ok_or("usage: zmodem-peer <send|recv> <path> [files...]")?;
    let target = args.get(2).ok_or("missing path")?;
    let link = zmodem::Link::new(|b| {
        let mut out = std::io::stdout().lock();
        out.write_all(&b)
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())
    });
    let input = link.clone();
    thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut b = [0; 65536];
        loop {
            match stdin.read(&mut b) {
                Ok(0) | Err(_) => {
                    input.eof();
                    break;
                }
                Ok(n) => input.feed(&b[..n]),
            }
        }
    });
    let mut c = zmodem::Codec::new(link);
    match mode.as_str() {
        "recv" => zmodem::receive(&mut c, &PathBuf::from(target), false, |_| {}),
        "send" => {
            c.hex(0, [0; 4])?;
            let first = c.wait(&[1], 20)?;
            let paths = args[2..].iter().map(PathBuf::from).collect::<Vec<_>>();
            let skipped = zmodem::send(&mut c, first, &paths, |_| {})?;
            if skipped.is_empty() {
                Ok(())
            } else {
                Err(format!("远端跳过了文件：{}", skipped.join("、")))
            }
        }
        _ => Err("mode must be send or recv".into()),
    }
}
