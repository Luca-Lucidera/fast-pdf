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

// ---------------------------------------------------------------------------------------------
// Synthetic documents: the multi-document tests below never depend on the benchmark PDFs.
// ---------------------------------------------------------------------------------------------

/// A minimal valid PDF with `pages` blank pages of `w` x `h` points.
pub(crate) fn tiny_pdf(pages: usize, w: u32, h: u32) -> Vec<u8> {
    let pages = pages.max(1);
    let mut objects: Vec<String> = Vec::new();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".to_string());
    let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", 3 + 2 * i)).collect();
    objects.push(format!("<< /Type /Pages /Kids [{}] /Count {pages} >>", kids.join(" ")));
    for i in 0..pages {
        objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Resources << >> /Contents {} 0 R >>", 4 + 2 * i));
        let content = "0.2 0.4 0.9 rg 20 20 100 60 re f\n";
        objects.push(format!("<< /Length {} >>\nstream\n{content}endstream", content.len()));
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    out
}

/// Writes a synthetic PDF to a file of its own in the temp directory and returns its path.
pub(crate) fn tiny_pdf_file(name: &str, pages: usize) -> String {
    let dir = std::env::temp_dir().join(format!("fast-pdf-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join(format!("{name}.pdf"));
    std::fs::write(&path, tiny_pdf(pages, 595, 842)).expect("write test pdf");
    path.to_string_lossy().to_string()
}

fn tile_jobs(doc: &DocState, scale: u32) -> Vec<(JobKey, u32)> {
    let (pw, ph) = doc.page_px(0, scale as f32 / 1000.0);
    let (nx, ny) = ((pw as u32).div_ceil(TILE), (ph as u32).div_ceil(TILE));
    let mut jobs = vec![(JobKey::Preview { page: 0 }, 0u32)];
    for ty in 0..ny {
        for tx in 0..nx {
            jobs.push((JobKey::Tile { page: 0, scale, tx, ty }, 10 + tx + ty));
        }
    }
    jobs
}

#[test]
fn synthetic_pdf_opens_and_renders() {
    let pdf = Pdf::from_bytes(tiny_pdf(3, 595, 842)).expect("synthetic PDF parses");
    assert_eq!(pdf.page_count(), 3);
    assert!(!pdf.doc.rebuilt, "the cross-reference table is valid");
    assert_eq!(pdf.page_size(0), (595.0, 842.0));
    let dl = pdf.display_list(0, false);
    let (w, h, px) = render_page(&pdf, &dl, 0.5);
    assert_eq!(px.len(), w * h * 4);
    let (ink, _) = ink_stats(&px);
    assert!(ink > 0.0, "the blue rectangle is painted");
}

#[test]
fn engine_schedules_two_documents_without_cancelling_either() {
    let a = Arc::new(DocState::open(&tiny_pdf_file("engine-two-a", 2), 11).unwrap());
    let b = Arc::new(DocState::open(&tiny_pdf_file("engine-two-b", 2), 12).unwrap());
    let engine = Engine::new(3);
    // The very same job keys for both documents: they must not shadow each other.
    let jobs = tile_jobs(&a, 1500);
    let mut wanted: Vec<(Arc<DocState>, JobKey, u32)> = Vec::new();
    for (key, prio) in &jobs {
        wanted.push((a.clone(), *key, *prio));
        wanted.push((b.clone(), *key, *prio));
    }
    engine.set_wanted_multi(&wanted);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut done: std::collections::HashSet<(u64, JobKey)> = std::collections::HashSet::new();
    while done.len() < wanted.len() && Instant::now() < deadline {
        for msg in engine.drain() {
            match msg {
                Msg::Tile { generation, key, w, h, data, .. } => {
                    assert_eq!(data.len(), (w * h * 4) as usize);
                    done.insert((generation, key));
                }
                Msg::Preview { generation, page, .. } => {
                    done.insert((generation, JobKey::Preview { page }));
                }
                Msg::Opened { .. } => panic!("unexpected"),
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    for (key, _) in &jobs {
        assert!(done.contains(&(11, *key)), "document A delivered {key:?}");
        assert!(done.contains(&(12, *key)), "document B delivered {key:?}");
    }
    assert_eq!(done.len(), wanted.len(), "every job ran exactly for its own document");
    assert_eq!(engine.cancelled(), 0, "neither document cancelled the other");
    assert_eq!(engine.load(), (0, 0));
}

#[test]
fn engine_keys_jobs_by_document_and_drops_only_what_is_unwanted() {
    let a = Arc::new(DocState::open(&tiny_pdf_file("engine-keys-a", 1), 21).unwrap());
    let b = Arc::new(DocState::open(&tiny_pdf_file("engine-keys-b", 1), 22).unwrap());
    // No workers: the queue can be inspected deterministically.
    let engine = Engine::new(0);
    let keys = [JobKey::Preview { page: 0 }, JobKey::Tile { page: 0, scale: 1000, tx: 0, ty: 0 }, JobKey::Tile { page: 0, scale: 1000, tx: 1, ty: 0 }];
    let mut wanted: Vec<(Arc<DocState>, JobKey, u32)> = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        wanted.push((a.clone(), *key, i as u32));
        wanted.push((b.clone(), *key, i as u32));
    }
    engine.set_wanted_multi(&wanted);
    assert_eq!(engine.load(), (6, 0), "three jobs per document, same keys");
    assert_eq!(engine.cancelled(), 0);

    // A job listed twice is queued once.
    let mut doubled = wanted.clone();
    doubled.extend(wanted.iter().cloned());
    engine.set_wanted_multi(&doubled);
    assert_eq!(engine.load(), (6, 0));
    assert_eq!(engine.cancelled(), 0);

    // Dropping one job of A leaves B's job with the same key alone.
    let fewer: Vec<_> = wanted.iter().filter(|(d, k, _)| !(d.generation == 21 && *k == keys[2])).cloned().collect();
    engine.set_wanted_multi(&fewer);
    assert_eq!(engine.load(), (5, 0));
    assert_eq!(engine.cancelled(), 1);

    // The single-document wrapper replaces the whole set: A's remaining jobs go.
    engine.set_wanted(&b, &[(keys[0], 0), (keys[1], 1)]);
    assert_eq!(engine.load(), (2, 0));
    assert_eq!(engine.cancelled(), 4);
}

#[test]
fn several_documents_open_in_parallel_with_their_own_generation() {
    let engine = Engine::new(1);
    let paths = [tiny_pdf_file("open-par-a", 1), tiny_pdf_file("open-par-b", 2), tiny_pdf_file("open-par-c", 3)];
    for (i, path) in paths.iter().enumerate() {
        engine.open(path.clone(), 30 + i as u64);
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut pages: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    while pages.len() < 3 && Instant::now() < deadline {
        for msg in engine.drain() {
            if let Msg::Opened { generation, result } = msg {
                let doc = result.expect("synthetic PDF opens");
                assert_eq!(doc.generation, generation);
                pages.insert(generation, doc.page_count());
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!((pages.get(&30), pages.get(&31), pages.get(&32)), (Some(&1), Some(&2), Some(&3)));
}

#[test]
fn document_caches_can_be_trimmed_and_rebuilt() {
    let doc = DocState::open(&tiny_pdf_file("trim-caches", 2), 40).unwrap();
    assert_eq!(doc.cache_bytes(), 0);
    let (first, spent) = doc.display_list(0);
    assert!(spent.is_some(), "the first request interprets the page");
    assert!(doc.cache_bytes() > 0);
    doc.trim_caches();
    assert_eq!(doc.cache_bytes(), 0);
    let (again, spent) = doc.display_list(0);
    assert!(spent.is_some(), "after a trim the page is interpreted again");
    assert_eq!(first.items.len(), again.items.len());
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
