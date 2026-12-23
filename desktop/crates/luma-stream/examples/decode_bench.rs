//! Decodes a file with the graphics card and with OpenH264, and compares
//! their pictures and speed. The file needs access unit delimiters:
//! ffmpeg -i in.mp4 -an -c:v h264_qsv -bf 0 -aud 1 out.h264
//! cargo run --release -p luma-stream --example decode_bench -- out.h264 [graphics cards to skip]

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
    use std::time::{Duration, Instant};

    use luma_stream::decoder::{OpenH264Decoder, VideoDecoder, YuvFrame};

    pub fn main() {
        env_logger::Builder::new().filter_level(log::LevelFilter::Info).init();
        let data = std::fs::read(std::env::args().nth(1).expect("a .h264 file")).unwrap();
        let starts: Vec<usize> = data.windows(5).enumerate().filter(|(_, w)| w[..4] == [0, 0, 0, 1] && w[4] & 31 == 9).map(|(i, _)| i).collect();
        let units: Vec<&[u8]> = starts.iter().enumerate().map(|(i, &s)| &data[s..starts.get(i + 1).copied().unwrap_or(data.len())]).collect();
        let first = std::env::args().nth(2).map_or(0, |n| n.parse().unwrap());
        let gpu: Box<dyn VideoDecoder> = Box::new(luma_stream::mf::MfDecoder::from_adapter(first).unwrap());
        let mut decoders = [gpu, Box::new(OpenH264Decoder::new().unwrap())];
        let mut times = [Vec::new(), Vec::new()];
        let (mut late, mut errors, mut worst) = ([0; 2], [0; 2], 0.0f64);
        let mut out = [YuvFrame::default(), YuvFrame::default()];
        for unit in &units {
            let mut ok = [false; 2];
            for i in 0..2 {
                let t = Instant::now();
                match decoders[i].decode(unit, &mut out[i]) {
                    Ok(true) => ok[i] = true,
                    Ok(false) => late[i] += 1,
                    Err(e) => {
                        if errors[i] == 0 { println!("{}: {e:#}", decoders[i].name()); }
                        errors[i] += 1;
                    }
                }
                times[i].push(t.elapsed());
            }
            if ok == [true; 2] {
                let [a, b] = &out;
                assert_eq!((a.width, a.height), (b.width, b.height));
                let mean = |a: &mut dyn Iterator<Item = (u8, u8)>| { let (mut s, mut n) = (0u64, 0u64); for (x, y) in a { s += x.abs_diff(y) as u64; n += 1; } s as f64 / n as f64 };
                let y = mean(&mut a.y.iter().copied().zip(b.y.iter().copied()));
                let u = mean(&mut a.u.iter().copied().step_by(2).zip(b.u.iter().copied()));
                let v = mean(&mut a.u.iter().copied().skip(1).step_by(2).zip(b.v.iter().copied()));
                worst = worst.max(y).max(u).max(v);
            }
            // Real frames arrive spaced out.
            std::thread::sleep(Duration::from_millis(4));
        }
        println!("{} pictures of {}x{}; biggest mean difference {worst:.3} of 255", units.len(), out[0].width, out[0].height);
        for i in 0..2 {
            times[i].sort();
            let at = |p: usize| times[i][(times[i].len() - 1) * p / 100].as_secs_f64() * 1000.0;
            println!("{:14} median {:.2} ms, 95% {:.2} ms, max {:.2} ms, late {}, errors {}", decoders[i].name(), at(50), at(95), at(100), late[i], errors[i]);
        }
    }
}
