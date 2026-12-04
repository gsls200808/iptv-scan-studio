use std::path::PathBuf;
use std::time::Instant;

use iptv_scan_studio_lib::imageutil::Img;
use iptv_scan_studio_lib::infer::LogoEngine;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(args.get(1).expect("frames dir"));
    let models = PathBuf::from(args.get(2).cloned().unwrap_or_else(|| "models".into()));
    let ort = PathBuf::from(
        args.get(3)
            .cloned()
            .unwrap_or_else(|| "runtime/onnxruntime.dll".into()),
    );
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.extension().map(|x| x == "jpg").unwrap_or(false))
        .collect();
    files.sort();
    files.truncate(4);
    let imgs: Vec<Img> = files
        .iter()
        .filter_map(|p| Img::from_path(p).ok())
        .collect();
    eprintln!("frames: {}", imgs.len());
    let t0 = Instant::now();
    let eng = LogoEngine::new(&models.join("logo"), &models.join("ocr"), &ort).expect("engine");
    eprintln!("load: {:?}", t0.elapsed());
    let t1 = Instant::now();
    let r = eng.recognize_frames(&imgs, true);
    eprintln!("infer: {:?}", t1.elapsed());
    println!("{}", serde_json::to_string_pretty(&r).unwrap());
}
