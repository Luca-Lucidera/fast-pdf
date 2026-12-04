//! Integration tests over the benchmark PDFs (skipped when the files are not available).

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::cli::bench_paths;
use crate::engine::{DocState, Engine, JobKey, Msg, TILE};
use crate::pdf::geom::IRect;
use crate::pdf::render::{render, render_page};
use crate::pdf::Pdf;

fn docs() -> Vec<Pdf> {
    bench_paths().iter().map(|p| Pdf::open(p).expect("benchmark PDF opens")).collect()
}

/// Fraction of pixels that are not white, and number of distinct quantised colours.
fn ink_stats(rgba: &[u8]) -> (f64, usize) {
    let mut ink = 0usize;
    let mut colors = std::collections::HashSet::new();
    for p in rgba.chunks_exact(4) {
        if p[0] < 245 || p[1] < 245 || p[2] < 245 {
            ink += 1;
        }
        colors.insert((p[0] >> 4, p[1] >> 4, p[2] >> 4));
    }
    (ink as f64 / (rgba.len() / 4) as f64, colors.len())
}

#[test]
fn benchmark_documents_open_with_expected_page_counts() {
    let d = docs();
    if d.is_empty() {
        eprintln!("benchmark PDFs not found: skipping");
        return;
    }
    let counts: Vec<usize> = d.iter().map(|p| p.page_count()).collect();
    assert_eq!(counts, vec![5, 65, 6, 5]);
    for p in &d {
        assert!(!p.doc.rebuilt, "xref streams parse without falling back to a rebuild");
        for i in 0..p.page_count() {
            let (w, h) = p.page_size(i);
            assert!(w > 100.0 && h > 100.0 && w < 3000.0 && h < 3000.0);
        }
    }
}

#[test]
fn every_page_renders_with_content() {
    for pdf in docs() {
        for i in 0..pdf.page_count() {
            let dl = pdf.display_list(i, false);
            assert!(!dl.items.is_empty(), "page {} has display items", i + 1);
            let (w, h, px) = render_page(&pdf, &dl, 0.25);
            assert_eq!(px.len(), w * h * 4);
            let (ink, colors) = ink_stats(&px);
            assert!(ink > 0.002, "page {} is not blank (ink {ink})", i + 1);
            assert!(colors >= 2, "page {} has more than one colour", i + 1);
            assert!(px.chunks_exact(4).all(|p| p[3] == 255), "output is opaque");
        }
    }
}

#[test]
fn text_is_extracted_through_tounicode() {
    let d = docs();
    if d.is_empty() {
        return;
    }
    let iron = d[0].display_list(1, true).text;
    assert!(iron.contains("Iron Planter"), "{}", &iron[..iron.len().min(200)]);
    assert!(iron.contains("metallo zincato"));
    let tecniche = d[2].display_list(1, true).text;
    assert!(tecniche.contains("Panche & Sedute"));
    let onda = d[3].display_list(1, true).text;
    assert!(onda.contains("OndaDomino"));
    let catalogo = d[1].display_list(4, true).text;
    assert!(catalogo.contains("MADE IN ITALY"));
}

#[test]
fn photographic_pages_decode_real_colour() {
    let d = docs();
    if d.is_empty() {
        return;
    }
    // CMYK/YCCK JPEGs (Iron Planter), YCbCr JPEGs (Catalogo), masked Flate images (OndaDomino).
    for (doc, page) in [(0usize, 2usize), (1, 4), (2, 1), (3, 1), (3, 3)] {
        let dl = d[doc].display_list(page, false);
        assert!(dl.image_count > 0);
        let (_, _, px) = render_page(&d[doc], &dl, 0.4);
        let (ink, colors) = ink_stats(&px);
        assert!(ink > 0.03 && colors > 60, "doc {doc} page {} looks photographic (ink {ink:.3}, {colors} colours)", page + 1);
    }
}

#[test]
fn tiles_match_the_full_page_render() {
    let d = docs();
    if d.is_empty() {
        return;
    }
    for (doc, page, scale) in [(0usize, 1usize, 1.37f32), (1, 16, 1.0), (3, 3, 0.83)] {
        let pdf = &d[doc];
        let dl = pdf.display_list(page, false);
        let (w, h, full) = render_page(pdf, &dl, scale);
        let t = 256i32;
        let mut worst = 0u8;
        let mut differing = 0usize;
        let mut ty = 0;
        while ty * t < h as i32 {
            let mut tx = 0;
            while tx * t < w as i32 {
                let area = IRect::new(tx * t, ty * t, ((tx + 1) * t).min(w as i32), ((ty + 1) * t).min(h as i32));
                let tile = render(pdf, &dl, scale, area, None).unwrap();
                let tw = area.width() as usize;
                for (row, line) in tile.chunks_exact(tw * 4).enumerate() {
                    let o = ((area.y0 as usize + row) * w + area.x0 as usize) * 4;
                    for (a, b) in line.iter().zip(&full[o..o + tw * 4]) {
                        let diff = a.abs_diff(*b);
                        if diff > 0 {
                            differing += 1;
                            worst = worst.max(diff);
                        }
                    }
                }
                tx += 1;
            }
            ty += 1;
        }
        assert!(worst <= 2, "doc {doc} page {}: tiles differ from the full render by {worst} levels ({differing} samples)", page + 1);
    }
}

#[test]
fn cancellation_stops_a_render() {
    let d = docs();
    if d.is_empty() {
        return;
    }
    let dl = d[1].display_list(16, false);
    let cancel = std::sync::atomic::AtomicBool::new(true);
    let (w, h) = ((dl.width * 2.0) as i32, (dl.height * 2.0) as i32);
    assert!(render(&d[1], &dl, 2.0, IRect::new(0, 0, w, h), Some(&cancel)).is_none());
}

#[test]
fn image_cache_is_bounded_and_shared() {
    let d = docs();
    if d.is_empty() {
        return;
    }
    let pdf = &d[1];
    for i in 0..pdf.page_count() {
        let dl = pdf.display_list(i, false);
        let _ = render_page(pdf, &dl, 0.3);
    }
    assert!(pdf.image_cache.bytes() <= crate::pdf::IMAGE_CACHE_BYTES + (64 << 20));
    let before = pdf.image_cache.misses.load(std::sync::atomic::Ordering::Relaxed);
    let dl = pdf.display_list(pdf.page_count() - 2, false);
    let _ = render_page(pdf, &dl, 0.3);
    let after = pdf.image_cache.misses.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(before, after, "re-rendering a recent page decodes nothing");
}

#[test]
fn engine_renders_tiles_and_previews_on_worker_threads() {
    let paths = bench_paths();
    if paths.is_empty() {
        return;
    }
    let doc = Arc::new(DocState::open(&paths[2], 7).unwrap());
    let engine = Engine::new(4);
    let scale = 1500u32;
    let (pw, ph) = doc.page_px(1, 1.5);
    let mut wanted = vec![(JobKey::Preview { page: 1 }, 0u32)];
    let (nx, ny) = ((pw as u32).div_ceil(TILE), (ph as u32).div_ceil(TILE));
    for ty in 0..ny {
        for tx in 0..nx {
            wanted.push((JobKey::Tile { page: 1, scale, tx, ty }, 10 + tx + ty));
        }
    }
    engine.set_wanted(&doc, &wanted);
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut tiles, mut previews) = (0usize, 0usize);
    while tiles + previews < wanted.len() && Instant::now() < deadline {
        for msg in engine.drain() {
            match msg {
                Msg::Tile { generation, w, h, data, .. } => {
                    assert_eq!(generation, 7);
                    assert_eq!(data.len(), (w * h * 4) as usize);
                    tiles += 1;
                }
                Msg::Preview { w, h, data, .. } => {
                    assert_eq!(data.len(), (w * h * 4) as usize);
                    previews += 1;
                }
                Msg::Opened { .. } => panic!("unexpected"),
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!((tiles, previews), ((nx * ny) as usize, 1));
    assert_eq!(engine.load(), (0, 0));
}

#[test]
fn engine_drops_stale_jobs() {
    let paths = bench_paths();
    if paths.is_empty() {
        return;
    }
    let doc = Arc::new(DocState::open(&paths[1], 1).unwrap());
    let engine = Engine::new(2);
    // Ask for a lot of work at a huge zoom, then immediately change our mind.
    let wanted: Vec<(JobKey, u32)> = (0..400u32).map(|i| (JobKey::Tile { page: 16, scale: 8000, tx: i % 20, ty: i / 20 }, i)).collect();
    engine.set_wanted(&doc, &wanted);
    engine.set_wanted(&doc, &[(JobKey::Preview { page: 0 }, 0)]);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut got_preview = false;
    let mut stale_tiles = 0;
    while Instant::now() < deadline && !(got_preview && engine.load() == (0, 0)) {
        for msg in engine.drain() {
            match msg {
                Msg::Preview { page: 0, .. } => got_preview = true,
                Msg::Tile { .. } => stale_tiles += 1,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(got_preview);
    assert!(stale_tiles <= 2, "stale tiles delivered: {stale_tiles}");
    assert!(engine.cancelled() >= 398);
}

#[test]
fn document_opens_asynchronously() {
    let paths = bench_paths();
    if paths.is_empty() {
        return;
    }
    let engine = Engine::new(1);
    engine.open(paths[0].clone(), 3);
    engine.open("Z:/definitely/missing.pdf".to_string(), 4);
    let deadline = Instant::now() + Duration::from_secs(20);
    let (mut ok, mut failed) = (false, false);
    while Instant::now() < deadline && !(ok && failed) {
        for msg in engine.drain() {
            if let Msg::Opened { generation, result } = msg {
                match (generation, result) {
                    (3, Ok(d)) => ok = d.page_count() == 5,
                    (4, Err(_)) => failed = true,
                    other => panic!("unexpected open result for generation {}", other.0),
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(ok && failed);
}

/// Writes the two-page sample protected with `user` / `owner` to a temporary file.
fn protected_sample(tag: &str, user: &str, owner: &str) -> (std::path::PathBuf, String) {
    use crate::pdf::writer::{fixtures, write_encrypted, EncryptOptions, EncryptionAlgo, PdfPermissions};
    let plain = Pdf::from_bytes(fixtures::sample_pdf()).unwrap();
    let opts = EncryptOptions { user_password: user.into(), owner_password: owner.into(), permissions: PdfPermissions::default(), algorithm: EncryptionAlgo::Aes256 };
    let dir = std::env::temp_dir().join(format!("fast-pdf-engine-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("protetto.pdf");
    std::fs::write(&path, write_encrypted(&plain.doc, &opts, &mut fixtures::test_rng(9)).unwrap()).unwrap();
    (dir, path.to_string_lossy().to_string())
}

#[test]
fn engine_reports_password_errors_and_opens_with_the_password() {
    use crate::pdf::document::OpenError;
    let (dir, path) = protected_sample("async", "utente", "padrone");
    let engine = Engine::new(1);
    engine.open(path.clone(), 1);
    engine.open_with_password(path.clone(), Some("sbagliata".into()), 2);
    engine.open_with_password(path.clone(), Some("utente".into()), 3);
    engine.open_with_password(path.clone(), Some("padrone".into()), 4);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = [false; 4];
    while Instant::now() < deadline && seen != [true; 4] {
        for msg in engine.drain() {
            let Msg::Opened { generation, result } = msg else { panic!("unexpected message") };
            match (generation, result) {
                (1, Err(OpenError::PasswordRequired)) => seen[0] = true,
                (2, Err(OpenError::WrongPassword)) => seen[1] = true,
                (3, Ok(d)) => seen[2] = d.page_count() == 2 && !d.pdf.doc.encryption().unwrap().owner_authenticated,
                (4, Ok(d)) => seen[3] = d.pdf.doc.encryption().unwrap().owner_authenticated,
                (g, r) => panic!("unexpected result for generation {g}: {:?}", r.map(|_| ()).map_err(|e| e.to_string())),
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(seen, [true; 4]);

    // The decrypted document renders through the regular job pipeline.
    let doc = DocState::open_with_password(&path, Some("utente"), 5).unwrap();
    assert!(DocState::open(&path, 6).is_err(), "the password-less API reports the lock as an error");
    let Some(Msg::Preview { w, h, data, .. }) = Engine::run_inline(&doc, JobKey::Preview { page: 0 }) else { panic!("no preview") };
    assert_eq!(data.len(), (w * h * 4) as usize);
    assert!(data.chunks_exact(4).any(|p| p[0] > 200 && p[1] < 90), "the red rectangle of the sample page is visible");
    let _ = std::fs::remove_dir_all(&dir);
}
