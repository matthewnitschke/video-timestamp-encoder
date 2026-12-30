mod cli;
mod date;
mod mask;
mod overlay;
mod rotate;
mod transcode;

use std::process::ExitCode;

use anyhow::{bail, Context, Result};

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
        Ok(cli::Outcome::Help) => {
            print!("{}", cli::USAGE);
            return Ok(());
        }
        Ok(cli::Outcome::Version) => {
            println!("video-date-overlay {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Ok(cli::Outcome::Run(options)) => options,
        Err(message) => {
            eprintln!("error: {message}\n");
            eprint!("{}", cli::USAGE);
            bail!("invalid arguments");
        }
    };

    if options.quiet {
        // libx264 and friends log per-run stats through libav; keep --quiet quiet.
        ffmpeg::log::set_level(ffmpeg::log::Level::Error);
    }

    let date_text = if options.no_overlay {
        None
    } else {
        let date = match &options.date {
            Some(text) => date::parse(text).map_err(|error| anyhow::anyhow!(error))?,
            None => {
                let filename = options
                    .input
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                date::from_filename(&filename).with_context(|| {
                    format!(
                        "could not infer a date from {filename:?}; pass --date MM/DD/YYYY"
                    )
                })?
            }
        };
        Some(date.text())
    };

    if !options.quiet {
        match &date_text {
            Some(text) => println!(
                "Burning {} into {} -> {}",
                text,
                options.input.display(),
                options.output.display()
            ),
            None => println!(
                "Processing {} -> {} (no overlay)",
                options.input.display(),
                options.output.display()
            ),
        }
        if let (Some(start), Some(end)) = (options.start, options.end) {
            println!("Trimming [{start:.3}s, {end:.3}s)");
        }
    }

    let report = transcode::run(&options, date_text.as_deref().unwrap_or(""))?;

    if !options.quiet {
        println!();
    }

    if options.benchmark {
        report_benchmark(&report);
    } else if !options.quiet {
        let seconds = report.elapsed.as_secs_f64();
        let fps = report.frames as f64 / seconds.max(1e-9);
        println!(
            "Done: {} frames in {:.2}s ({:.1} fps) with {}, {:.1} MiB",
            report.frames,
            seconds,
            fps,
            report.encoder,
            report.output_bytes as f64 / (1024.0 * 1024.0),
        );
    }

    Ok(())
}

fn report_benchmark(report: &transcode::Report) {
    let seconds = report.elapsed.as_secs_f64();
    let fps = report.frames as f64 / seconds.max(1e-9);
    let ms = |duration: std::time::Duration| duration.as_secs_f64() * 1000.0;

    println!("Benchmark");
    println!("  resolution : {}x{}", report.width, report.height);
    println!(
        "  font size  : {:.0}px",
        report.font_size
    );
    println!("  encoder    : {}", report.encoder);
    if report.rotation != rotate::Rotation::None {
        println!("  rotation   : {:?}", report.rotation);
    }
    println!("  frames     : {}", report.frames);
    println!("  total      : {:.3}s ({:.1} fps)", seconds, fps);
    println!(
        "  decode     : {:8.1} ms  ({:5.1}%)",
        ms(report.decode),
        percent(report.decode, report.elapsed)
    );
    println!(
        "  overlay    : {:8.1} ms  ({:5.1}%)",
        ms(report.overlay),
        percent(report.overlay, report.elapsed)
    );
    println!("  format     : {:8.1} ms", ms(report.scale));
    let encode = report.send + report.receive + report.write;
    println!(
        "  encode     : {:8.1} ms  ({:5.1}%)",
        ms(encode),
        percent(encode, report.elapsed)
    );
    println!("    send     : {:8.1} ms", ms(report.send));
    println!("    receive  : {:8.1} ms", ms(report.receive));
    println!("    write    : {:8.1} ms", ms(report.write));
    println!(
        "  output     : {:.2} MiB",
        report.output_bytes as f64 / (1024.0 * 1024.0)
    );
}

fn percent(part: std::time::Duration, total: std::time::Duration) -> f64 {
    part.as_secs_f64() / total.as_secs_f64().max(1e-9) * 100.0
}
