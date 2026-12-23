//! Decodes an H.265 file with the graphics card and compares every byte with
//! ffmpeg's pictures (H.265 has only one right answer). The file needs access
//! unit delimiters and no B-frames:
//! ffmpeg -i in.mp4 -an -c:v libx265 -tune zerolatency -x265-params aud=1 out.h265
//! ffmpeg -i out.h265 -pix_fmt nv12 -f rawvideo out.nv12
//! cargo run --release -p luma-stream --example hevc_check -- out.h265 out.nv12 [graphics cards to skip]

#[cfg(windows)]
fn main() {
    windows_only::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This checks Windows' decoders; tests/clips.rs checks the others.");
}

#[cfg(windows)]
mod windows_only {
    use std::io::Read;
    use std::time::{Duration, Instant};

    use luma_stream::decoder::{VideoDecoder, YuvFrame};
    use luma_stream::dxva::HevcDecoder;

    pub fn main() {
        env_logger::Builder::new().filter_level(log::LevelFilter::Info).init();
        let args: Vec<String> = std::env::args().collect();
        let data = std::fs::read(&args[1]).unwrap();
        let mut right = std::io::BufReader::new(std::fs::File::open(&args[2]).unwrap());
        let starts: Vec<usize> = data.windows(5).enumerate().filter(|(_, w)| w[..4] == [0, 0, 0, 1] && w[4] >> 1 & 63 == 35).map(|(i, _)| i).collect();
        let mut decoder = HevcDecoder::from_adapter(args.get(3).map_or(0, |n| n.parse().unwrap())).unwrap();
        let (mut out, mut times, mut wrong, mut errors) = (YuvFrame::default(), Vec::new(), 0, 0);
        for (i, &start) in starts.iter().enumerate() {
            let unit = &data[start..starts.get(i + 1).copied().unwrap_or(data.len())];
            let t = Instant::now();
            let result = decoder.decode(unit, &mut out);
            times.push(t.elapsed());
            if !matches!(result, Ok(true)) {
                if errors == 0 {
                    println!("picture {i}: {result:?}");
                }
                errors += 1;
            }
            let (mut y, mut uv) = (vec![0; out.y.len()], vec![0; out.u.len()]);
            right.read_exact(&mut y).unwrap();
            right.read_exact(&mut uv).unwrap();
            if y != out.y || uv != out.u {
                if wrong == 0 {
                    println!("picture {i} is wrong");
                }
                wrong += 1;
            }
            // Real frames arrive spaced out.
            std::thread::sleep(Duration::from_millis(4));
        }
        times.sort();
        let at = |p: usize| times[(times.len() - 1) * p / 100].as_secs_f64() * 1000.0;
        println!("{} pictures of {}x{}: {wrong} wrong, {errors} errors; median {:.2} ms, 95% {:.2} ms, max {:.2} ms", starts.len(), out.width, out.height, at(50), at(95), at(100));
    }
}
