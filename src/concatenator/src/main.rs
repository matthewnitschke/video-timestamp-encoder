mod canvas;
mod chapters;
mod cli;
mod concat;
mod paths;
mod probe;
mod remux;
mod report;
mod rotate;

use std::process::ExitCode;

use anyhow::{bail, Context as _, Result};

use crate::cli::Outcome;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    if let Err(error) = ffmpeg::init() {
        bail!("failed to initialize ffmpeg: {error}");
    }

    let options = match cli::parse(std::env::args()) {
        Ok(Outcome::Help) => {
            print!("{}", cli::USAGE);
            return Ok(());
        }
        Ok(Outcome::Version) => {
            println!("video-concat {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Ok(Outcome::Run(options)) => options,
        Err(message) => {
            eprintln!("error: {message}\n");
            eprint!("{}", cli::USAGE);
            bail!("invalid arguments");
        }
    };

    if options.quiet {
        ffmpeg::log::set_level(ffmpeg::log::Level::Error);
    }

    let infos = options
        .inputs
        .iter()
        .map(|input| probe::probe(input))
        .collect::<Result<Vec<_>>>()
        .context("probing inputs")?;

    if !options.quiet {
        println!(
            "Concatenating {} clip{} -> {}",
            infos.len(),
            if infos.len() == 1 { "" } else { "s" },
            options.output.display()
        );
    }

    let report = concat::run(&options, &infos)?;

    if options.benchmark {
        report_benchmark(&report);
    } else if !options.quiet {
        println!();
    }

    if !options.quiet && !options.benchmark {
        let seconds = report.elapsed.as_secs_f64();
        let fps = report.frames as f64 / seconds.max(1e-9);
        if report.remux {
            println!(
                "Done: {} packets remuxed in {:.2}s -> {}x{} @ {:.3}fps, {:.1} MiB",
                report.frames,
                seconds,
                report.width,
                report.height,
                report.fps.numerator() as f64 / report.fps.denominator() as f64,
                report.output_bytes as f64 / (1024.0 * 1024.0),
            );
        } else {
            println!(
                "Done: {} frames in {:.2}s ({:.1} fps) -> {}x{} @ {:.3}fps with {}, {:.1} MiB",
                report.frames,
                seconds,
                fps,
                report.width,
                report.height,
                report.fps.numerator() as f64 / report.fps.denominator() as f64,
                report.encoder,
                report.output_bytes as f64 / (1024.0 * 1024.0),
            );
        }
    }

    Ok(())
}

fn report_benchmark(report: &report::Report) {
    let seconds = report.elapsed.as_secs_f64();
    let ms = |duration: std::time::Duration| duration.as_secs_f64() * 1000.0;
    let percent = |part: std::time::Duration| {
        part.as_secs_f64() / seconds.max(1e-9) * 100.0
    };

    println!("Benchmark");
    println!("  mode       : {}", if report.remux { "stream copy (no re-encode)" } else { "re-encode" });
    println!("  canvas     : {}x{}", report.width, report.height);
    println!(
        "  fps        : {:.3}",
        report.fps.numerator() as f64 / report.fps.denominator() as f64
    );
    println!("  encoder    : {}", report.encoder);
    println!("  frames     : {}", report.frames);
    if report.chapters > 0 {
        println!("  chapters   : {}", report.chapters);
    }
    println!("  total      : {:.3}s", seconds);
    if !report.remux {
        println!(
            "  decode     : {:8.1} ms  ({:5.1}%)",
            ms(report.decode),
            percent(report.decode)
        );
        println!(
            "  scale      : {:8.1} ms  ({:5.1}%)",
            ms(report.scale),
            percent(report.scale)
        );
        println!(
            "  audio      : {:8.1} ms  ({:5.1}%)",
            ms(report.audio),
            percent(report.audio)
        );
        println!(
            "  encode     : {:8.1} ms  ({:5.1}%)",
            ms(report.encode),
            percent(report.encode)
        );
    }
    println!(
        "  output     : {:.2} MiB",
        report.output_bytes as f64 / (1024.0 * 1024.0)
    );
}
