//! In-memory PDF page previews. Pages are rasterized to PNG with hayro, a
//! pure-Rust renderer, and handed to the UI as data URLs. Nothing is written
//! to disk and PDF content never reaches the privileged webview.

use crate::models::AttachmentPreview;
use crate::security::detect_image_mime;
use crate::strings::preview::PDF_UNAVAILABLE;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::Instant;

/// Pages rendered per document; later pages only set `pages_truncated`.
pub(crate) const MAX_RENDERED_PAGES: usize = 20;
/// Widest rendered page, in pixels.
pub(crate) const MAX_PAGE_WIDTH: u32 = 1600;
/// Largest rendered page, in pixels.
pub(crate) const MAX_PAGE_PIXELS: u64 = 4_000_000;
/// PNG bytes per document before base64, so one preview stays bounded over IPC.
pub(crate) const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
/// Wall-clock budget for one preview, including queueing and worker cleanup.
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const PDF_WORKER_ARGUMENT: &str = "--postal-snap-pdf-worker";
const MAX_WORKER_OUTPUT_BYTES: usize = MAX_OUTPUT_BYTES * 4 / 3 + 64 * 1024;
#[cfg(not(test))]
static PDF_WORKER_SLOTS: Semaphore = Semaphore::const_new(1);
/// Never upscale past 2x; small pages stay small.
const MAX_SCALE: f32 = 2.0;

/// Rendered pages for one PDF.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RenderedPdf {
    pub pages: Vec<String>,
    pub page_count: u32,
    pub pages_truncated: bool,
}

/// Render a PDF in a bounded child process so the deadline can stop parsing.
pub(crate) async fn render_pdf_pages(
    filename: String,
    bytes: Vec<u8>,
) -> Result<AttachmentPreview, String> {
    if bytes.len() > crate::commands::attachments::MAX_PREVIEW_BYTES {
        return Err("This attachment is too large to preview.".into());
    }
    let size = bytes.len() as u64;
    #[cfg(test)]
    let rendered = guard(|| {
        render_document_with_deadline(
            &bytes,
            MAX_OUTPUT_BYTES,
            Some(std::time::Instant::now() + PREVIEW_TIMEOUT),
        )
    })?;
    #[cfg(not(test))]
    let rendered = {
        let deadline = Instant::now() + PREVIEW_TIMEOUT;
        let executable = std::env::current_exe().map_err(|_| PDF_UNAVAILABLE.to_string())?;
        let mut command = Command::new(executable);
        command
            .env_clear()
            .arg(PDF_WORKER_ARGUMENT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let worker = tokio::spawn(run_worker_process(
            command,
            bytes,
            deadline,
            &PDF_WORKER_SLOTS,
        ));
        let output = tokio::time::timeout_at(deadline, worker)
            .await
            .map_err(|_| PDF_UNAVAILABLE.to_string())?
            .map_err(|_| PDF_UNAVAILABLE.to_string())??;
        let response: WorkerResponse =
            serde_json::from_slice(&output).map_err(|_| PDF_UNAVAILABLE.to_string())?;
        response
            .rendered
            .ok_or_else(|| PDF_UNAVAILABLE.to_string())?
    };
    Ok(AttachmentPreview {
        filename,
        content_type: "application/pdf".into(),
        size,
        text: None,
        image_data_url: None,
        pages: Some(rendered.pages),
        page_count: Some(rendered.page_count),
        pages_truncated: rendered.pages_truncated,
    })
}

#[derive(serde::Serialize, serde::Deserialize)]
struct WorkerResponse {
    rendered: Option<RenderedPdf>,
}

/// The worker reads one bounded PDF from stdin and writes one bounded result.
/// This runs before Tauri starts when the application uses the private switch.
pub(crate) fn worker_main() -> i32 {
    if worker_limits::install().is_err() {
        return 1;
    }
    let mut bytes = Vec::new();
    let stdin = std::io::stdin();
    let mut limited = std::io::Read::take(
        stdin.lock(),
        crate::commands::attachments::MAX_PREVIEW_BYTES as u64 + 1,
    );
    if std::io::Read::read_to_end(&mut limited, &mut bytes).is_err() {
        return 1;
    }
    let rendered = if bytes.len() <= crate::commands::attachments::MAX_PREVIEW_BYTES
        && bytes.starts_with(b"%PDF-")
    {
        guard(|| {
            render_document_with_deadline(
                &bytes,
                MAX_OUTPUT_BYTES,
                Some(std::time::Instant::now() + PREVIEW_TIMEOUT),
            )
        })
        .ok()
    } else {
        None
    };
    let stdout = std::io::stdout();
    let mut output = stdout.lock();
    if serde_json::to_writer(&mut output, &WorkerResponse { rendered }).is_err()
        || std::io::Write::flush(&mut output).is_err()
    {
        1
    } else {
        0
    }
}

/// Hold the only worker slot until its child exits, even after caller timeout.
async fn run_worker_process(
    mut command: Command,
    bytes: Vec<u8>,
    deadline: Instant,
    slots: &Semaphore,
) -> Result<Vec<u8>, String> {
    let _permit = tokio::time::timeout_at(deadline, slots.acquire())
        .await
        .map_err(|_| PDF_UNAVAILABLE.to_string())?
        .map_err(|_| PDF_UNAVAILABLE.to_string())?;
    command.kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| PDF_UNAVAILABLE.to_string())?;
    #[cfg(target_os = "macos")]
    let pid = child.id().ok_or_else(|| PDF_UNAVAILABLE.to_string())?;
    let result = tokio::time::timeout_at(deadline, async {
        let exchange = async {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| PDF_UNAVAILABLE.to_string())?;
            stdin
                .write_all(&bytes)
                .await
                .map_err(|_| PDF_UNAVAILABLE.to_string())?;
            drop(stdin);
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| PDF_UNAVAILABLE.to_string())?;
            let mut output = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let count = stdout
                    .read(&mut chunk)
                    .await
                    .map_err(|_| PDF_UNAVAILABLE.to_string())?;
                if count == 0 {
                    break;
                }
                if output.len().saturating_add(count) > MAX_WORKER_OUTPUT_BYTES {
                    return Err(PDF_UNAVAILABLE.to_string());
                }
                output.extend_from_slice(&chunk[..count]);
            }
            let status = child
                .wait()
                .await
                .map_err(|_| PDF_UNAVAILABLE.to_string())?;
            if !status.success() {
                return Err(PDF_UNAVAILABLE.to_string());
            }
            Ok(output)
        };
        #[cfg(target_os = "macos")]
        {
            tokio::select! {
                result = exchange => result,
                _ = worker_limits::monitor_memory(pid) => Err(PDF_UNAVAILABLE.to_string()),
            }
        }
        #[cfg(not(target_os = "macos"))]
        exchange.await
    })
    .await;
    match result {
        Ok(Ok(output)) => Ok(output),
        _ => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(PDF_UNAVAILABLE.to_string())
        }
    }
}

/// Run `work`, turning a panic into an error so one bad file fails one task.
pub(crate) fn guard<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(result) => result,
        Err(_) => Err(PDF_UNAVAILABLE.to_string()),
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod worker_limits {
    pub(super) fn install() -> Result<(), ()> {
        #[cfg(not(target_os = "macos"))]
        let address_space = libc::rlimit {
            rlim_cur: 512 * 1024 * 1024,
            rlim_max: 512 * 1024 * 1024,
        };
        let cpu_time = libc::rlimit {
            rlim_cur: 9,
            rlim_max: 10,
        };
        // The short-lived child alone receives these limits.
        #[cfg(not(target_os = "macos"))]
        if unsafe { libc::setrlimit(libc::RLIMIT_AS, &address_space) } != 0 {
            return Err(());
        }
        let cpu_ok = unsafe { libc::setrlimit(libc::RLIMIT_CPU, &cpu_time) } == 0;
        cpu_ok.then_some(()).ok_or(())
    }

    /// Darwin rejects RLIMIT_AS; the parent enforces a sampled footprint cap.
    #[cfg(target_os = "macos")]
    pub(super) async fn monitor_memory(pid: u32) {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(10));
        loop {
            tick.tick().await;
            let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
            let result = unsafe {
                libc::proc_pid_rusage(
                    pid as libc::pid_t,
                    libc::RUSAGE_INFO_V2,
                    usage.as_mut_ptr().cast(),
                )
            };
            if result != 0 {
                if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    std::future::pending::<()>().await;
                }
                // An unreadable live child cannot be monitored safely.
                return;
            }
            let usage = unsafe { usage.assume_init() };
            if usage.ri_phys_footprint.max(usage.ri_resident_size) > 512 * 1024 * 1024 {
                return;
            }
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod worker_limits {
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_BASIC_LIMIT_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    pub(super) fn install() -> Result<(), ()> {
        unsafe {
            let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).map_err(|_| ())?;
            let limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
                BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    LimitFlags: JOB_OBJECT_LIMIT_PROCESS_MEMORY
                        | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..Default::default()
                },
                ProcessMemoryLimit: 512 * 1024 * 1024,
                ..Default::default()
            };
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .map_err(|_| ())?;
            AssignProcessToJobObject(job, GetCurrentProcess()).map_err(|_| ())?;
            // Keep the raw job handle open; close-on-exit kills this worker.
        }
        Ok(())
    }
}

fn fits_pixel_caps(width: f32, height: f32, scale: f32) -> bool {
    if !scale.is_finite() || scale <= 0.0 {
        return false;
    }
    let pw = f64::from((width * scale).ceil()).max((f64::from(width) * f64::from(scale)).ceil());
    let ph = f64::from((height * scale).ceil()).max((f64::from(height) * f64::from(scale)).ceil());
    pw.is_finite()
        && ph.is_finite()
        && pw >= 1.0
        && ph >= 1.0
        && pw <= f64::from(MAX_PAGE_WIDTH)
        && pw * ph <= MAX_PAGE_PIXELS as f64
}

/// Scale that fits a page inside the width and pixel caps. None when the
/// page size is unusable.
pub(crate) fn fit_scale(width: f32, height: f32) -> Option<f32> {
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return None;
    }
    let w = f64::from(width);
    let h = f64::from(height);
    let by_width = f64::from(MAX_PAGE_WIDTH) / w;
    // A 1-pixel minimum scaled dimension bounds ultra-tall pages too.
    let by_height = MAX_PAGE_PIXELS as f64 / h;
    let by_pixels = (MAX_PAGE_PIXELS as f64 / (w * h)).sqrt();
    let mut scale = f64::from(MAX_SCALE)
        .min(by_width)
        .min(by_height)
        .min(by_pixels) as f32;
    for _ in 0..8 {
        if fits_pixel_caps(width, height, scale) {
            return Some(scale);
        }
        let pw = (w * f64::from(scale)).ceil().max(1.0);
        let ph = (h * f64::from(scale)).ceil().max(1.0);
        let next = if pw > f64::from(MAX_PAGE_WIDTH) {
            ((f64::from(MAX_PAGE_WIDTH) - 0.5) / w) as f32
        } else {
            let ratio = ((MAX_PAGE_PIXELS as f64 - 1.0) / (pw * ph))
                .sqrt()
                .min(0.9999);
            ((f64::from(scale) * ratio) as f32).min(f32::from_bits(scale.to_bits() - 1))
        };
        if !(next.is_finite() && next > 0.0 && next < scale) {
            break;
        }
        scale = next;
    }
    fits_pixel_caps(width, height, scale).then_some(scale)
}

/// Render the first pages of a PDF. Encrypted, malformed or empty files error.
#[cfg(test)]
pub(crate) fn render_document(bytes: &[u8]) -> Result<RenderedPdf, String> {
    render_document_with_deadline(bytes, MAX_OUTPUT_BYTES, None)
}

#[cfg(test)]
fn render_document_within(bytes: &[u8], budget: usize) -> Result<RenderedPdf, String> {
    render_document_with_deadline(bytes, budget, None)
}

/// Like `render_document`, stopping once PNG bytes hit `budget` or the wall deadline expires.
fn render_document_with_deadline(
    bytes: &[u8],
    budget: usize,
    deadline: Option<std::time::Instant>,
) -> Result<RenderedPdf, String> {
    let unavailable = || PDF_UNAVAILABLE.to_string();
    let pdf = Pdf::new(bytes.to_vec()).map_err(|_| unavailable())?;
    let pages = pdf.pages();
    let page_count = pages.len();
    if page_count == 0 {
        return Err(unavailable());
    }
    let interpreter = InterpreterSettings::default();
    let render = RenderSettings::default();
    let cache = RenderCache::new();
    let mut rendered = Vec::with_capacity(page_count.min(MAX_RENDERED_PAGES));
    let mut spent = 0usize;
    for page in pages.iter().take(MAX_RENDERED_PAGES) {
        if deadline.is_some_and(|limit| std::time::Instant::now() >= limit) {
            return Err(unavailable());
        }
        let (width, height) = page.render_dimensions();
        let scale = fit_scale(width, height).ok_or_else(unavailable)?;
        let pixmap = hayro::render(
            page,
            &cache,
            &interpreter,
            &render,
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        );
        let (pw, ph) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
        if pw == 0
            || ph == 0
            || pw > MAX_PAGE_WIDTH
            || u64::from(pw) * u64::from(ph) > MAX_PAGE_PIXELS
        {
            return Err(unavailable());
        }
        let png = pixmap.into_png().map_err(|_| unavailable())?;
        if detect_image_mime(&png) != Some("image/png") {
            return Err(unavailable());
        }
        if spent.saturating_add(png.len()) > budget {
            break;
        }
        spent += png.len();
        rendered.push(format!("data:image/png;base64,{}", STANDARD.encode(&png)));
    }
    if rendered.is_empty() {
        return Err(unavailable());
    }
    Ok(RenderedPdf {
        page_count: u32::try_from(page_count).unwrap_or(u32::MAX),
        pages_truncated: rendered.len() < page_count,
        pages: rendered,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::attachments::preview_bytes;
    use crate::security::detect_image_mime;

    fn test_worker_command(mode: &str) -> Command {
        let executable = std::env::current_exe().unwrap();
        let mut command = Command::new(executable);
        command
            .args([
                "--exact",
                "pdf_preview::tests::pdf_worker_child_fixture",
                "--nocapture",
            ])
            .env("POSTAL_SNAP_PDF_TEST_CHILD", mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command
    }

    /// A small, valid PDF with one filled rectangle per page.
    fn build_pdf(pages: &[(u32, u32)]) -> Vec<u8> {
        let count = pages.len();
        let kids: String = (0..count).map(|i| format!("{} 0 R ", 3 + 2 * i)).collect();
        let mut bodies: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {count} >>").into_bytes(),
        ];
        for (i, (w, h)) in pages.iter().enumerate() {
            bodies.push(
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Contents {} 0 R /Resources << >> >>",
                    4 + 2 * i
                )
                .into_bytes(),
            );
            let content = format!("0 0 1 rg 0 0 {w} {h} re f");
            bodies.push(
                format!(
                    "<< /Length {} >>\nstream\n{content}\nendstream",
                    content.len()
                )
                .into_bytes(),
            );
        }
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in bodies.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n", i + 1).into_bytes());
            out.extend(body);
            out.extend(b"\nendobj\n");
        }
        let xref_at = out.len();
        out.extend(format!("xref\n0 {}\n", bodies.len() + 1).into_bytes());
        out.extend(b"0000000000 65535 f \n");
        for offset in offsets {
            out.extend(format!("{offset:010} 00000 n \n").into_bytes());
        }
        out.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
                bodies.len() + 1
            )
            .into_bytes(),
        );
        out
    }

    /// Same shape as `build_pdf`, but with an /Encrypt entry that needs a
    /// user password nobody has.
    fn build_encrypted_pdf() -> Vec<u8> {
        let o = "00".repeat(32);
        let u = "11".repeat(32);
        let bodies = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_string(),
            format!("<< /Filter /Standard /V 1 /R 2 /O <{o}> /U <{u}> /P -4 >>"),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in bodies.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).into_bytes());
        }
        let xref_at = out.len();
        out.extend(format!("xref\n0 {}\n", bodies.len() + 1).into_bytes());
        out.extend(b"0000000000 65535 f \n");
        for offset in offsets {
            out.extend(format!("{offset:010} 00000 n \n").into_bytes());
        }
        out.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R /Encrypt 4 0 R /ID [<00> <00>] >>\nstartxref\n{xref_at}\n%%EOF\n",
                bodies.len() + 1
            )
            .into_bytes(),
        );
        out
    }

    fn png_dimensions(png: &[u8]) -> (u32, u32) {
        assert_eq!(&png[12..16], b"IHDR", "not a PNG header");
        let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(png[20..24].try_into().unwrap());
        (w, h)
    }

    fn decode_page(url: &str) -> Vec<u8> {
        let payload = url
            .strip_prefix("data:image/png;base64,")
            .expect("page must be a PNG data URL");
        STANDARD.decode(payload).expect("valid base64")
    }

    // Failure modes, listed before the implementation:
    // FM1 malformed bytes error without panicking.
    // FM2 a password-protected PDF errors.
    // FM3 a PDF with no pages errors.
    // FM4 more than 20 pages renders 20 and sets pages_truncated.
    // FM5 exactly 20 pages is not truncated.
    // FM6 wide or large pages are scaled under the width and pixel caps.
    // FM7 every page is a PNG that passes image sniffing.
    // FM8 a panic inside the work becomes an error; FM9 unusable sizes have no scale.
    // FM10 a .pdf name without %PDF magic is refused; FM11 oversize bytes are refused.
    // FM12 the PNG output budget stops rendering and sets pages_truncated.
    // FM13 work past timeout errors; FM14 boundary sizes stay within pixel/width caps.

    #[test]
    fn fm1_malformed_pdf_is_an_error_not_a_panic() {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        bytes.extend(std::iter::repeat_n(0xA5u8, 4096));
        bytes.extend(b"\nstartxref\n999999\n%%EOF");
        assert!(render_document(&bytes).is_err());
        assert!(render_document(b"%PDF-").is_err());
        assert!(render_document(&[]).is_err());
    }

    #[test]
    fn fm2_encrypted_pdf_is_an_error() {
        let bytes = build_encrypted_pdf();
        let loaded = hayro::hayro_syntax::Pdf::new(bytes.clone());
        assert!(
            matches!(
                loaded,
                Err(hayro::hayro_syntax::LoadPdfError::Decryption(_))
            ),
            "fixture must be rejected for encryption, not for malformation"
        );
        assert!(render_document(&bytes).is_err());
    }

    #[test]
    fn fm3_pdf_without_pages_is_an_error() {
        assert!(render_document(&build_pdf(&[])).is_err());
    }

    #[test]
    fn fm4_page_cap_sets_truncation() {
        let pages = vec![(100, 100); 25];
        let rendered = render_document(&build_pdf(&pages)).expect("valid pdf");
        assert_eq!(rendered.pages.len(), MAX_RENDERED_PAGES);
        assert_eq!(rendered.page_count, 25);
        assert!(rendered.pages_truncated);
    }

    #[test]
    fn fm12_output_budget_stops_rendering_and_marks_truncation() {
        let bytes = build_pdf(&[(100, 100), (100, 100)]);
        assert!(render_document_within(&bytes, 1).is_err(), "no page fits");

        let full = render_document(&bytes).expect("valid pdf");
        let first_png = decode_page(&full.pages[0]).len();
        let partial = render_document_within(&bytes, first_png).expect("first page fits");
        assert_eq!(partial.pages.len(), 1);
        assert_eq!(partial.page_count, 2);
        assert!(partial.pages_truncated);
    }

    #[tokio::test]
    async fn fm13_work_past_time_limit_is_an_error() {
        let slots = tokio::sync::Semaphore::const_new(1);
        let slow = run_worker_process(
            test_worker_command("slow"),
            Vec::new(),
            Instant::now() + Duration::from_millis(25),
            &slots,
        )
        .await;
        assert!(slow.is_err());
        assert_eq!(slots.available_permits(), 1);

        let fast = run_worker_process(
            test_worker_command("fast"),
            Vec::new(),
            Instant::now() + Duration::from_secs(5),
            &slots,
        )
        .await;
        assert!(fast.is_ok());
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn pdf_worker_child_fixture() {
        if std::env::var("POSTAL_SNAP_PDF_TEST_CHILD").as_deref() == Ok("production") {
            std::process::exit(worker_main());
        }
        #[cfg(target_os = "macos")]
        if std::env::var("POSTAL_SNAP_PDF_TEST_CHILD").as_deref() == Ok("memory") {
            let bytes = vec![0xA5u8; 600 * 1024 * 1024];
            std::hint::black_box(&bytes);
            std::thread::sleep(Duration::from_secs(5));
        }
        if matches!(
            std::env::var("POSTAL_SNAP_PDF_TEST_CHILD").as_deref(),
            Ok("slow")
        ) {
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    // Failure modes: real worker limits reject every PDF on macOS; an RSS
    // overrun or deadline leaves a live child or holds the only worker slot.
    #[tokio::test]
    async fn audit_real_pdf_worker_renders_with_production_limits() {
        let slots = Semaphore::const_new(1);
        let output = run_worker_process(
            test_worker_command("production"),
            build_pdf(&[(120, 80)]),
            Instant::now() + PREVIEW_TIMEOUT,
            &slots,
        )
        .await
        .expect("production worker must accept a valid PDF");
        let marker = b"{\"rendered\":";
        let start = output
            .windows(marker.len())
            .position(|w| w == marker)
            .unwrap();
        let response: WorkerResponse = serde_json::from_slice(&output[start..]).unwrap();
        let rendered = response.rendered.unwrap();
        assert_eq!(rendered.page_count, 1);
        assert_eq!(
            detect_image_mime(&decode_page(&rendered.pages[0])),
            Some("image/png")
        );
        assert_eq!(slots.available_permits(), 1);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn audit_mac_pdf_worker_memory_overrun_is_killed_and_reaped() {
        let slots = Semaphore::const_new(1);
        let started = Instant::now();
        let result = run_worker_process(
            test_worker_command("memory"),
            Vec::new(),
            Instant::now() + Duration::from_secs(3),
            &slots,
        )
        .await;
        assert!(result.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "memory cap must fire before the deadline"
        );
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn fm5_exact_page_cap_is_not_truncated() {
        let pages = vec![(100, 100); MAX_RENDERED_PAGES];
        let rendered = render_document(&build_pdf(&pages)).expect("valid pdf");
        assert_eq!(rendered.pages.len(), MAX_RENDERED_PAGES);
        assert_eq!(rendered.page_count, MAX_RENDERED_PAGES as u32);
        assert!(!rendered.pages_truncated);
    }

    #[test]
    fn fm6_width_and_pixel_caps_hold() {
        let wide = render_document(&build_pdf(&[(5000, 100)])).expect("valid pdf");
        let (w, h) = png_dimensions(&decode_page(&wide.pages[0]));
        assert!(w <= MAX_PAGE_WIDTH && h > 0, "wide page was {w}x{h}");

        let square = render_document(&build_pdf(&[(3000, 3000)])).expect("valid pdf");
        let (w, h) = png_dimensions(&decode_page(&square.pages[0]));
        assert!(
            u64::from(w) * u64::from(h) <= MAX_PAGE_PIXELS,
            "was {w}x{h}"
        );
    }

    #[test]
    fn fm7_every_page_passes_image_sniffing() {
        let rendered = render_document(&build_pdf(&[(120, 80), (60, 200)])).expect("valid pdf");
        assert_eq!(rendered.pages.len(), 2);
        for url in &rendered.pages {
            let png = decode_page(url);
            assert_eq!(detect_image_mime(&png), Some("image/png"));
        }
    }

    #[test]
    fn fm8_panic_inside_work_becomes_error() {
        let result: Result<(), String> = guard(|| panic!("boom"));
        assert!(result.is_err());
        let ok: Result<u8, String> = guard(|| Ok(7));
        assert_eq!(ok, Ok(7));
    }

    #[test]
    fn fm9_unusable_page_sizes_have_no_scale() {
        assert_eq!(fit_scale(0.0, 100.0), None);
        assert_eq!(fit_scale(100.0, -1.0), None);
        assert_eq!(fit_scale(f32::NAN, 100.0), None);
        assert_eq!(fit_scale(f32::INFINITY, 100.0), None);
        let scale = fit_scale(3000.0, 3000.0).expect("usable");
        assert!(3000.0 * scale * 3000.0 * scale <= MAX_PAGE_PIXELS as f32 * 1.001);
    }

    #[tokio::test]
    async fn fm10_pdf_name_without_magic_is_refused() {
        let text = b"Hello, this is not a PDF.".to_vec();
        let result = preview_bytes("notes.pdf".into(), "application/pdf", text).await;
        assert!(result.is_err());
        let result = preview_bytes(
            "notes.pdf".into(),
            "application/octet-stream",
            b"MZ\x90".to_vec(),
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn fm11_oversize_pdf_is_refused_before_parsing() {
        let bytes = vec![0u8; crate::commands::attachments::MAX_PREVIEW_BYTES + 1];
        let result = preview_bytes("big.pdf".into(), "application/pdf", bytes).await;
        assert_eq!(
            result.unwrap_err(),
            "This attachment is too large to preview."
        );
    }

    #[tokio::test]
    async fn valid_pdf_previews_through_preview_bytes() {
        let preview = preview_bytes("doc.pdf".into(), "application/pdf", build_pdf(&[(64, 64)]))
            .await
            .expect("valid pdf");
        assert_eq!(preview.page_count, Some(1));
        assert!(!preview.pages_truncated);
        assert_eq!(preview.pages.as_ref().map(Vec::len), Some(1));
        assert!(preview.image_data_url.is_none());
    }

    #[test]
    fn fm14_boundary_pages_never_fail_pixel_or_width_cap_rounding() {
        let cases = [
            (2000u32, 2001u32),
            (1600, 2501),
            (2001, 2000),
            (1601, 2500),
            (2828, 1415),
            (1601, 100),
        ];
        for (w, h) in cases {
            let scale = fit_scale(w as f32, h as f32).expect("usable page size");
            let ceil_w = (w as f32 * scale).ceil() as u64;
            let ceil_h = (h as f32 * scale).ceil() as u64;
            assert!(
                ceil_w <= u64::from(MAX_PAGE_WIDTH),
                "{w}x{h} scale {scale} rounded width to {ceil_w} (> {MAX_PAGE_WIDTH})"
            );
            assert!(
                ceil_w * ceil_h <= MAX_PAGE_PIXELS,
                "{w}x{h} scale {scale} rounded pixels to {} (> {MAX_PAGE_PIXELS})",
                ceil_w * ceil_h
            );
            let rendered = render_document(&build_pdf(&[(w, h)]))
                .unwrap_or_else(|err| panic!("{w}x{h} failed to render cleanly: {err}"));
            let (pw, ph) = png_dimensions(&decode_page(&rendered.pages[0]));
            assert!(pw <= MAX_PAGE_WIDTH, "{w}x{h} rendered width {pw}");
            assert!(
                u64::from(pw) * u64::from(ph) <= MAX_PAGE_PIXELS,
                "{w}x{h} rendered {pw}x{ph}"
            );
        }
    }

    #[test]
    fn expired_deadline_aborts_pdf_page_loop() {
        let pdf = build_pdf(&[(200, 200), (200, 200)]);
        let past = std::time::Instant::now() - std::time::Duration::from_secs(1);
        assert!(render_document_with_deadline(&pdf, MAX_OUTPUT_BYTES, Some(past)).is_err());
    }
}
