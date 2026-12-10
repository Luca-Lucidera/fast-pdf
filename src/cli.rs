//! Command-line modes: `--info`, `--text`, `--render-png`, `--encrypt`, `--bench`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::pdf::document::OpenError;
use crate::pdf::geom::IRect;
use crate::pdf::render::{predecode, render_page};
use crate::pdf::writer::{export_encrypted, EncryptOptions, EncryptionAlgo, PdfPermissions};
use crate::pdf::Pdf;
use crate::{png, sys, win_assoc};

pub const BENCH_FILES: [&str; 4] = ["IT-Iron-Planter-WEB.pdf", "Catalogo-Domino-2026-light.pdf", "IT-Informazioni-Tecniche-Complementi-dArredo-2025-WEB.pdf", "IT-OndaDomino-2025_compressed.pdf"];

/// Locates the benchmark directory (next to the project, or via `PDFRS_BENCH_DIR`).
pub fn bench_dir() -> Option<std::path::PathBuf> {
    if let Ok(d) = std::env::var("PDFRS_BENCH_DIR") {
        let p = std::path::PathBuf::from(d);
        if p.is_dir() {
            return Some(p);
        }
    }
    let mut starts: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        starts.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        starts.push(exe);
    }
    starts.push(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    for s in starts {
        let mut cur: Option<&std::path::Path> = Some(&s);
        while let Some(c) = cur {
            let cand = c.join("benchmarks");
            if cand.join(BENCH_FILES[0]).is_file() {
                return Some(cand);
            }
            cur = c.parent();
        }
    }
    None
}

pub fn bench_paths() -> Vec<String> {
    match bench_dir() {
        Some(d) => BENCH_FILES.iter().map(|f| d.join(f).to_string_lossy().to_string()).filter(|p| std::path::Path::new(p).is_file()).collect(),
        None => Vec::new(),
    }
}

struct Args {
    flags: Vec<(String, Option<String>)>,
    positional: Vec<String>,
}

impl Args {
    fn parse(args: &[String], valued: &[&str]) -> Args {
        let mut flags = Vec::new();
        let mut positional = Vec::new();
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if let Some(name) = a.strip_prefix("--") {
                if let Some((k, v)) = name.split_once('=') {
                    flags.push((k.to_string(), Some(v.to_string())));
                } else if valued.contains(&name) && i + 1 < args.len() {
                    flags.push((name.to_string(), Some(args[i + 1].clone())));
                    i += 1;
                } else {
                    flags.push((name.to_string(), None));
                }
            } else {
                positional.push(a.clone());
            }
            i += 1;
        }
        Args { flags, positional }
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.flags.iter().find(|(n, _)| n == k).and_then(|(_, v)| v.as_deref())
    }
    fn num<T: std::str::FromStr>(&self, k: &str) -> Option<T> {
        self.get(k).and_then(|v| v.parse().ok())
    }
    fn has(&self, k: &str) -> bool {
        self.flags.iter().any(|(n, _)| n == k)
    }
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn cli_mode(args: &[String]) -> Option<&str> {
    args.iter()
        .find(|a| {
            matches!(
                a.as_str(),
                "--info"
                    | "--text"
                    | "--render-png"
                    | "--encrypt"
                    | "--bench"
                    | "--profile-images"
                    | "--register-default"
                    | "--unregister-default"
                    | "--help"
                    | "-h"
            )
        })
        .map(String::as_str)
}

pub fn is_cli_mode(args: &[String]) -> bool {
    cli_mode(args).is_some()
}

/// Runs a CLI mode if one was requested. Returns the process exit code, or `None` to start the UI.
pub fn run(args: &[String]) -> Option<i32> {
    let mode = cli_mode(args)?;
    let a = Args::parse(
        args,
        &[
            "page",
            "pages",
            "scale",
            "width",
            "out",
            "out-dir",
            "threads",
            "info",
            "text",
            "render-png",
            "repeat",
            "profile-images",
            "password",
            "encrypt",
            "user-password",
            "owner-password",
            "algo",
            "exe",
        ],
    );
    let code = match mode {
        "--help" | "-h" => {
            println!(
                "fpdf - visualizzatore PDF nativo (motore PDF scritto da zero)\n\n\
                 USO:\n  fpdf [file.pdf ...]                      apre l'interfaccia grafica (un PDF per scheda); senza file mostra\n                                           \
                 la Home con gli ultimi aperti (al primo avvio, il tour di benvenuto)\n  \
                 fpdf --info <file.pdf>                   struttura del documento\n  \
                 fpdf --text <file.pdf> [--page N]        estrae il testo\n  \
                 fpdf --render-png <file.pdf> [--page N | --pages A-B | --pages all]\n                    \
                 [--scale S | --width PX] [--out file.png | --out-dir dir]\n  \
                 fpdf --encrypt <in.pdf> --out <out.pdf> --user-password <pw> [--owner-password <pw>]\n                    \
                 [--algo aes256|aes128] [--no-print] [--no-copy] [--no-modify] [--no-annotate]\n                    \
                 esporta una copia protetta da password (AES-256 se non indicato)\n  \
                 fpdf --bench [file.pdf ...] [--scale S] [--threads N]\n  \
                 fpdf --register-default [--exe <path>] [--no-settings]\n                    \
                 registra FPDF su Windows come gestore dei file .pdf e apre le Impostazioni app predefinite\n  \
                 fpdf --unregister-default                rimuove la registrazione .pdf di FPDF da Windows\n  \
                 fpdf --snap out.png [--scene iron|catalogo|catalogo-dark|diag|split|password|proteggi|firma|firma-crea|home|home-empty|onboarding|update|update-doc|update-downloading|update-dark] [--size WxH]\n                    \
                 istantanea PNG dell'interfaccia GPUI\n\n\
                 PDF PROTETTI:\n  \
                 --password <pw>  password (utente o proprietario) per --info, --text, --render-png, --encrypt;\n                   \
                 senza la password corretta il comando termina con codice 3\n\n\
                 TASTIERA:\n  \
                 Ctrl+O apri   Ctrl+G vai alla pagina   Ctrl+F cerca   Ctrl+B miniature   F12 / Ctrl+Maiusc+D overlay diagnostica\n  \
                 Ctrl+C copia testo selezionato   Ctrl+A seleziona testo della pagina   V strumento seleziona   H strumento mano\n  \
                 Alt+Home torna alla Home   nella Home: Ctrl+F cerca nei recenti, Esc torna al documento\n  \
                 + / - zoom   Ctrl+0 100%   W adatta larghezza   P adatta pagina   Ctrl+rotella zoom sul puntatore\n  \
                 frecce, PagSu/PagGiu, Spazio, Home/Fine scorrimento e navigazione\n  \
                 modalit\u{e0} Firma: Canc/Backspace rimuove la firma selezionata   Esc annulla il posizionamento\n\n\
                 SCHEDE:\n  \
                 Ctrl+T nuova scheda   Ctrl+W chiudi scheda   Ctrl+1..9 vai alla scheda 1..9\n  \
                 Ctrl+Tab / Ctrl+PagGiu scheda successiva   Ctrl+Maiusc+Tab / Ctrl+PagSu scheda precedente\n  \
                 clic centrale su una scheda per chiuderla   trascina uno o pi\u{f9} PDF nella finestra per aprirli\n\n\
                 VISTA DIVISA:\n  \
                 Ctrl+\\ affianca (sinistra | destra)   Ctrl+Maiusc+\\ impila (sopra / sotto)   di nuovo per il pannello singolo\n  \
                 Ctrl+Alt+Sinistra / Ctrl+Alt+Destra (o Alt+Maiusc+frecce) fuoco al pannello di sinistra / destra;\n  \
                 con un solo pannello agganciano la scheda attiva a quel lato\n  \
                 trascina una scheda sull'area di lavoro per agganciarla a Sinistra / Destra (Sopra / Sotto vicino ai bordi)\n  \
                 trascina il divisore per ridimensionare, doppio clic per 50/50   clic o rotella in un pannello per dargli il fuoco\n\n\
                 AMBIENTE:\n  \
                 PDFRS_BENCH_DIR  cartella dei PDF di benchmark    PDFRS_DIAG=1  apri overlay diagnostica all'avvio\n  \
                 PDFRS_STATE_DIR  cartella di stato e anteprime (predefinita: %LOCALAPPDATA%\\fpdf)\n  \
                 PDFRS_SIGNATURES  file della libreria delle firme    PDFRS_SIGN_SAVE_AS  salva il PDF firmato senza finestra di dialogo\n"
            );
            0
        }
        "--info" => info(&a),
        "--text" => text(&a),
        "--render-png" => render_png(&a),
        "--encrypt" => encrypt(&a),
        "--profile-images" => profile_images(&a),
        "--register-default" => register_default(&a),
        "--unregister-default" => unregister_default(),
        _ => bench(&a),
    };
    Some(code)
}

fn register_default(a: &Args) -> i32 {
    let exe = match a.get("exe") {
        Some(p) => std::path::PathBuf::from(p),
        None => match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("errore: impossibile determinare il percorso dell'eseguibile: {e}");
                return 1;
            }
        },
    };
    if let Err(e) = win_assoc::register_pdf_association(&exe) {
        eprintln!("errore: {e}");
        return 1;
    }
    println!("FPDF registrato su Windows per i file .pdf ({})", exe.display());
    if win_assoc::is_default_pdf_app() {
        println!("FPDF è già l'app predefinita per i file .pdf.");
    } else {
        if let Some(cur) = win_assoc::current_pdf_default_progid() {
            println!("App predefinita attuale per .pdf: {cur}");
        }
        if !a.has("no-settings") {
            if win_assoc::open_default_apps_settings() {
                println!("Aperte le Impostazioni di Windows su FPDF: clicca su \"Imposta come predefinita\" per confermare.");
            } else {
                println!("Apri Impostazioni > App > App predefinite > FPDF e clicca su \"Imposta come predefinita\".");
            }
        }
    }
    0
}

fn unregister_default() -> i32 {
    if let Err(e) = win_assoc::unregister_pdf_association() {
        eprintln!("errore: {e}");
        return 1;
    }
    println!("Registrazione di FPDF come gestore .pdf rimossa.");
    0
}

fn input(a: &Args, flag: &str) -> Option<String> {
    a.get(flag).map(|s| s.to_string()).or_else(|| a.positional.first().cloned())
}

fn open(a: &Args, flag: &str) -> Result<(String, Pdf), i32> {
    let Some(path) = input(a, flag) else {
        eprintln!("errore: manca il percorso del PDF");
        return Err(2);
    };
    match Pdf::open_with_password(&path, a.get("password")) {
        Ok(p) => Ok((path, p)),
        Err(e @ (OpenError::PasswordRequired | OpenError::WrongPassword)) => {
            eprintln!("errore: {e} (indica la password con --password <pw>)");
            Err(3)
        }
        Err(e) => {
            eprintln!("errore: {e}");
            Err(1)
        }
    }
}

/// `--encrypt`: exports a password-protected copy of a document.
fn encrypt(a: &Args) -> i32 {
    let Some(out) = a.get("out").map(|s| s.to_string()) else {
        eprintln!("errore: manca il file di destinazione (--out <out.pdf>)");
        return 2;
    };
    let user_password = a.get("user-password").unwrap_or("").to_string();
    let owner_password = a.get("owner-password").unwrap_or("").to_string();
    if user_password.is_empty() && owner_password.is_empty() {
        eprintln!("errore: manca --user-password <pw> (oppure --owner-password <pw> per limitare solo i permessi)");
        return 2;
    }
    let algorithm = match a.get("algo") {
        None => EncryptionAlgo::Aes256,
        Some(name) => match EncryptionAlgo::parse(name) {
            Some(algo) => algo,
            None => {
                eprintln!("errore: algoritmo sconosciuto \"{name}\" (valori ammessi: aes256, aes128)");
                return 2;
            }
        },
    };
    let permissions = PdfPermissions { allow_print: !a.has("no-print"), allow_copy: !a.has("no-copy"), allow_modify: !a.has("no-modify"), allow_annotations: !a.has("no-annotate") };
    let (path, pdf) = match open(a, "encrypt") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let t = Instant::now();
    let opts = EncryptOptions { user_password, owner_password, permissions, algorithm };
    match export_encrypted(&pdf.doc, &out, &opts) {
        Ok(size) => {
            println!("{path} -> {out}: {} pagine, {:.1} KB, {}, {:.1} ms", pdf.page_count(), size as f64 / 1024.0, algorithm.label(), ms(t));
            0
        }
        Err(e) => {
            eprintln!("errore: {e}");
            1
        }
    }
}

fn info(a: &Args) -> i32 {
    let t = Instant::now();
    let (path, pdf) = match open(a, "info") {
        Ok(v) => v,
        Err(c) => return c,
    };
    println!("file:      {path}");
    println!("apertura:  {:.2} ms", ms(t));
    println!("versione:  {}{}", pdf.doc.version, if pdf.doc.rebuilt { " (xref ricostruita)" } else { "" });
    println!("oggetti:   {}", pdf.doc.object_count());
    println!("pagine:    {}", pdf.page_count());
    if let Some(h) = pdf.doc.encryption() {
        let p = PdfPermissions::from_flags(h.permissions);
        let yn = |b: bool| if b { "sì" } else { "no" };
        println!("cifratura: {}, aperto con la password {}", h.describe(), if h.owner_authenticated { "proprietario" } else { "utente" });
        println!("permessi:  stampa {}, copia {}, modifica {}, annotazioni {}", yn(p.allow_print), yn(p.allow_copy), yn(p.allow_modify), yn(p.allow_annotations));
    }
    for key in ["Title", "Author", "Creator", "Producer"] {
        if let Some(v) = pdf.doc.info_string(key) {
            println!("{key:<10} {v}");
        }
    }
    for i in 0..pdf.page_count() {
        let (w, h) = pdf.page_size(i);
        let t = Instant::now();
        let dl = pdf.display_list(i, false);
        println!("  pagina {:>3}: {:>8.2} x {:<8.2} pt  elementi {:>6}  clip {:>5}  glifi {:>6}  immagini {:>4}  tracciati {:>6}  ({:.1} ms)", i + 1, w, h, dl.items.len(), dl.clips.len(), dl.glyph_count, dl.image_count, dl.path_count, ms(t));
    }
    0
}

fn text(a: &Args) -> i32 {
    let (_, pdf) = match open(a, "text") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let pages: Vec<usize> = match a.num::<usize>("page") {
        Some(p) => vec![p.saturating_sub(1)],
        None => (0..pdf.page_count()).collect(),
    };
    for p in pages {
        let dl = pdf.display_list(p, true);
        println!("----- pagina {} -----", p + 1);
        println!("{}", dl.text);
    }
    0
}

fn page_list(a: &Args, count: usize) -> Vec<usize> {
    if let Some(p) = a.num::<usize>("page") {
        return vec![p.clamp(1, count.max(1)) - 1];
    }
    match a.get("pages") {
        Some("all") => (0..count).collect(),
        Some(spec) => {
            let mut out = Vec::new();
            for part in spec.split(',') {
                if let Some((lo, hi)) = part.split_once('-') {
                    let lo = lo.trim().parse::<usize>().unwrap_or(1).max(1);
                    let hi = hi.trim().parse::<usize>().unwrap_or(count).min(count);
                    out.extend((lo..=hi).map(|p| p - 1));
                } else if let Ok(p) = part.trim().parse::<usize>() {
                    if p >= 1 && p <= count {
                        out.push(p - 1);
                    }
                }
            }
            out
        }
        None => vec![0],
    }
}

fn render_png(a: &Args) -> i32 {
    let (path, pdf) = match open(a, "render-png") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let pages = page_list(a, pdf.page_count());
    let stem = std::path::Path::new(&path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "page".into());
    let out_dir = a.get("out-dir").unwrap_or(".").to_string();
    for &p in &pages {
        let (pw, _) = pdf.page_size(p);
        let scale = match a.num::<f32>("width") {
            Some(w) => w / pw,
            None => a.num::<f32>("scale").unwrap_or(1.5),
        };
        let t0 = Instant::now();
        let dl = pdf.display_list(p, false);
        let t_dl = ms(t0);
        let t1 = Instant::now();
        let (w, h, rgba) = render_page(&pdf, &dl, scale);
        let t_r = ms(t1);
        let out = match a.get("out") {
            Some(o) if pages.len() == 1 => o.to_string(),
            _ => format!("{out_dir}/{stem}-p{:03}.png", p + 1),
        };
        if let Err(e) = png::write(&out, w, h, &rgba) {
            eprintln!("errore: {e}");
            return 1;
        }
        let dec = pdf.image_cache.decode_nanos.swap(0, Ordering::Relaxed) as f64 / 1e6;
        let miss = pdf.image_cache.misses.swap(0, Ordering::Relaxed);
        println!("pagina {:>3}: {w}x{h} px  display list {t_dl:.1} ms  raster {t_r:.1} ms (di cui decodifica di {miss} immagini {dec:.1} ms)  -> {out}", p + 1);
    }
    0
}

/// Renders every page of `pdf` on `threads` workers; returns (megapixels, per-page ms).
fn render_all(pdf: &Pdf, scale: f32, threads: usize) -> (f64, Vec<f64>) {
    let n = pdf.page_count();
    let next = AtomicUsize::new(0);
    let results = std::sync::Mutex::new(vec![0.0f64; n]);
    let pixels = AtomicUsize::new(0);
    // Threads left over when there are fewer pages than workers decode images within a page.
    let inner = if threads > 1 { (threads / n.clamp(1, threads)).max(1) } else { 1 };
    std::thread::scope(|s| {
        for _ in 0..threads.clamp(1, n.max(1)) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    break;
                }
                let t = Instant::now();
                let dl = pdf.display_list(i, false);
                if inner > 1 {
                    // Same path as the viewer: the images of one page are decoded in parallel.
                    let area = IRect::new(0, 0, (dl.width * scale).ceil() as i32, (dl.height * scale).ceil() as i32);
                    predecode(pdf, &dl, scale, area, inner, None);
                }
                let (w, h, data) = render_page(pdf, &dl, scale);
                std::hint::black_box(&data);
                pixels.fetch_add(w * h, Ordering::Relaxed);
                results.lock().unwrap()[i] = ms(t);
            });
        }
    });
    (pixels.load(Ordering::Relaxed) as f64 / 1e6, results.into_inner().unwrap())
}

fn bench(a: &Args) -> i32 {
    let files: Vec<String> = if a.positional.is_empty() { bench_paths() } else { a.positional.clone() };
    if files.is_empty() {
        eprintln!("errore: nessun PDF di benchmark trovato (passa i file o imposta PDFRS_BENCH_DIR)");
        return 2;
    }
    let scale = a.num::<f32>("scale").unwrap_or(1.5);
    let threads = a.num::<usize>("threads").unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4));
    println!("fpdf benchmark - scala {scale} ({:.0} dpi), {threads} thread, build {}", scale * 72.0, if cfg!(debug_assertions) { "debug" } else { "release" });
    println!();
    let mut failed = false;
    for f in &files {
        let name = std::path::Path::new(f).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        // -- open (best of 5, includes reading the file from disk cache)
        let mut open_ms = f64::MAX;
        for _ in 0..5 {
            let t = Instant::now();
            match Pdf::open(f) {
                Ok(p) => {
                    std::hint::black_box(&p);
                    open_ms = open_ms.min(ms(t));
                }
                Err(e) => {
                    eprintln!("{name}: errore: {e}");
                    failed = true;
                    break;
                }
            }
        }
        let Ok(pdf) = Pdf::open(f) else { continue };
        let n = pdf.page_count();
        // -- first page, cold caches
        let t = Instant::now();
        let dl = pdf.display_list(0, false);
        let first_dl = ms(t);
        let t = Instant::now();
        let (w, h, _px) = render_page(&pdf, &dl, scale);
        let first_render = ms(t);
        // -- first page preview (low resolution, cold)
        let cold = Pdf::open(f).unwrap();
        let t = Instant::now();
        let dlp = cold.display_list(0, false);
        let pscale = 240.0 / dlp.width;
        let _ = render_page(&cold, &dlp, pscale);
        let preview_ms = ms(t);
        drop(cold);
        // -- first page again, warm caches
        let t = Instant::now();
        let _ = render_page(&pdf, &dl, scale);
        let warm = ms(t);
        drop(dl);
        // -- whole document, sequential, fresh caches
        let seq_pdf = Pdf::open(f).unwrap();
        let t = Instant::now();
        let (mp, per_page) = render_all(&seq_pdf, scale, 1);
        let seq_ms = ms(t);
        drop(seq_pdf);
        // -- whole document, parallel, fresh caches
        let par_pdf = Pdf::open(f).unwrap();
        let t = Instant::now();
        let (_, _) = render_all(&par_pdf, scale, threads);
        let par_ms = ms(t);
        let cache_mb = par_pdf.image_cache.bytes() as f64 / 1048576.0;
        let (ws, peak) = sys::memory_mb();
        drop(par_pdf);
        let slowest = per_page.iter().cloned().fold(0.0, f64::max);
        let mut sorted = per_page.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
        println!("{name}  ({:.1} MB, {n} pagine)", pdf.file_size as f64 / 1048576.0);
        println!("  apertura documento ........... {open_ms:>9.2} ms");
        println!("  prima pagina (anteprima 240px) {preview_ms:>9.2} ms   (a freddo, display list + raster)");
        println!("  prima pagina {w}x{h} ...... {:>9.2} ms   (display list {first_dl:.1} + raster {first_render:.1}, a freddo)", first_dl + first_render);
        println!("  prima pagina, cache calde .... {warm:>9.2} ms");
        println!("  documento intero, 1 thread ... {seq_ms:>9.1} ms   {:.1} pag/s, {:.1} MP/s (mediana {median:.1} ms, max {slowest:.1} ms/pag)", n as f64 / (seq_ms / 1000.0), mp / (seq_ms / 1000.0));
        println!("  documento intero, {threads:>2} thread .. {par_ms:>9.1} ms   {:.1} pag/s, {:.1} MP/s", n as f64 / (par_ms / 1000.0), mp / (par_ms / 1000.0));
        println!("  memoria: working set {ws:.0} MB (picco del processo {peak:.0} MB), cache immagini {cache_mb:.0} MB");
        println!();
        drop(pdf);
    }
    if failed {
        1
    } else {
        0
    }
}

/// Diagnostic: per-image decode timings of the selected pages.
fn profile_images(a: &Args) -> i32 {
    let (_, pdf) = match open(a, "profile-images") {
        Ok(v) => v,
        Err(c) => return c,
    };
    let mut seen = std::collections::HashSet::new();
    for p in page_list(a, pdf.page_count()) {
        let dl = pdf.display_list(p, false);
        for e in &dl.items {
            if let crate::pdf::content::Item::Image { img, .. } | crate::pdf::content::Item::Stencil { img, .. } = &e.item {
                if seen.insert(img.id) {
                    let (desc, samples_ms, total_ms) = img.profile(&pdf.doc);
                    println!("pagina {:>3}  campioni {samples_ms:>7.1} ms  totale {total_ms:>7.1} ms  {desc}", p + 1);
                }
            }
        }
    }
    0
}
