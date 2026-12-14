use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::{Duration, Instant};

use chrono::Utc;
use evegen::{Batch, Generator, parse_args};

fn main() {
    let args = match parse_args(std::env::args().skip(1), Utc::now()) {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };
    if let Err(e) = run(args) {
        eprintln!("evegen: {e}");
        std::process::exit(1);
    }
}

fn open(path: &str) -> std::io::Result<Box<dyn Write>> {
    Ok(if path == "-" {
        Box::new(BufWriter::new(std::io::stdout().lock()))
    } else {
        Box::new(BufWriter::with_capacity(1 << 20, File::create(path)?))
    })
}

fn run(args: evegen::Args) -> std::io::Result<()> {
    let mut out = open(&args.out)?;
    match args.rate {
        None => {
            let mut batch = Batch::new(args.cfg.clone());
            let (mut lines, mut bytes) = (0u64, 0u64);
            while let Some(chunk) = batch.next_chunk() {
                for l in chunk {
                    out.write_all(l.as_bytes())?;
                    out.write_all(b"\n")?;
                    lines += 1;
                    bytes += l.len() as u64 + 1;
                }
            }
            out.flush()?;
            eprintln!(
                "evegen: {lines} lines, {bytes} bytes, scanner host {}",
                batch.generator().scanner_ip()
            );
        }
        Some(rate) => {
            // Live: append at `rate` lines/s, timestamps = now. Ctrl-C to stop.
            let mut gen_ = Generator::new(args.cfg);
            eprintln!(
                "evegen: live at {rate} lines/s, scanner host {}",
                gen_.scanner_ip()
            );
            let t0 = Instant::now();
            let tick = Duration::from_millis(100);
            let (mut written, mut next_stats) = (0f64, 0u64);
            loop {
                let target = t0.elapsed().as_secs_f64() * rate;
                while written < target {
                    let now = Utc::now();
                    if t0.elapsed().as_secs() >= next_stats {
                        let l = gen_.stats_line(now, t0.elapsed().as_secs() as i64, written as u64);
                        writeln!(out, "{l}")?;
                        written += 1.0;
                        next_stats += 8;
                    }
                    for l in gen_.live_lines(now) {
                        writeln!(out, "{l}")?;
                        written += 1.0;
                    }
                }
                out.flush()?;
                std::thread::sleep(tick);
            }
        }
    }
    Ok(())
}
