use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mm_core::download::{
    contains_separator, extract_urls, is_youtube, long_dir, matching_cookie, mtime_flag,
    parse_http_url, recode_args, site_arg_matches, too_long, url_host_is, with_warnings,
    ytdlp_challenge, ytdlp_cookie_retry, Backend, JobCookie,
};
use mm_core::events::{CoreEvent, EventSink, SharedEventSink};
use mm_core::runtime::{RuntimeConfig, ToolRuntime};
use mm_core::{DownloadRequest, DownloadState, Engine, Policy, Settings};

fn cookie(domain: &str, content: &str) -> JobCookie {
    JobCookie {
        domain: domain.into(),
        content: content.into(),
    }
}

#[test]
fn detects_enametoolong_errors() {
    assert!(too_long(
        "ERROR: unable to open for writing: [Errno 36] File name too long: '/tmp/a'"
    ));
    assert!(too_long("OSError: [Errno 36] File name too long"));
    assert!(too_long("os error 36"));
    assert!(too_long("ENAMETOOLONG"));
    assert!(!too_long("HTTP Error 404: Not Found"));
}

#[test]
fn classifies_long_path_components() {
    let directory = "OSError: [Errno 36] File name too long: './nhentai/697736 [Torinuki] A very long gallery directory title that goes on and on and on/nhentai_697736_009.webp.part'";
    assert!(long_dir(directory), "long folder");
    let filename = "OSError: [Errno 36] File name too long: './nhentai/697736/this_is_a_very_long_individual_file_name_that_keeps_going.webp.part'";
    assert!(!long_dir(filename), "long file");

    let directory_only = "OSError: [Errno 36] File name too long: './nhentai/697736 [Torinuki] A very long gallery directory title that goes on and on and on/'";
    assert!(long_dir(directory_only), "long folder ending in separator");
    assert!(!long_dir("no path here"));
}

#[test]
fn host_checks_ignore_paths_and_queries() {
    assert!(url_host_is(
        "https://www.youtube.com/watch?v=1",
        "youtube.com"
    ));
    assert!(url_host_is("https://music.youtube.com/", "youtube.com"));
    assert!(url_host_is("https://youtu.be/abc", "youtu.be"));
    assert!(url_host_is(
        "https://open.spotify.com/track/1",
        "spotify.com"
    ));

    assert!(!url_host_is(
        "https://example.com/?next=youtube.com",
        "youtube.com"
    ));
    assert!(!url_host_is("https://notyoutube.com/x", "youtube.com"));
    assert!(!url_host_is("not a url", "youtube.com"));
}

#[test]
fn youtube_challenge_failures_say_what_to_update() {
    let error = "ERROR: [youtube] x: Requested format is not available";
    let hinted = ytdlp_challenge(error.to_string(), true);
    assert!(hinted.contains("Requested format is not available"));
    assert!(hinted.contains("yt-dlp-ejs"));
    assert_eq!(ytdlp_challenge(error.to_string(), false), error);
    assert!(!ytdlp_challenge(String::new(), true).is_empty());
}

#[test]
fn errors_carry_every_collected_warning() {
    let warnings = vec![
        "WARNING: [youtube] [jsc] n challenge solving failed".to_string(),
        "WARNING: Only images are available for download".to_string(),
    ];
    let error = with_warnings(
        "ERROR: [youtube] x: Requested format is not available".into(),
        &warnings,
    );
    assert!(error.contains("Requested format is not available"));
    assert!(error.contains("n challenge solving failed"));
    assert!(error.contains("Only images are available"));

    assert_eq!(with_warnings("ERROR: x".into(), &[]), "ERROR: x");
    assert_eq!(
        with_warnings(String::new(), &warnings),
        "",
        "no error line keeps the exit-status message"
    );
}

#[test]
fn only_cookie_related_errors_are_retried_without_cookies() {
    assert!(ytdlp_cookie_retry(
        "ERROR: [youtube] x: Sign in to confirm you're not a bot"
    ));
    assert!(ytdlp_cookie_retry("HTTP Error 403: Forbidden"));
    assert!(ytdlp_cookie_retry("Unable to load cookies"));
    assert!(!ytdlp_cookie_retry(
        "ERROR: [youtube] x: Requested format is not available. Use --list-formats"
    ));
    assert!(!ytdlp_cookie_retry("ERROR: Unsupported URL"));
    assert!(!ytdlp_cookie_retry(
        "ERROR: [youtube] x: Requested format is not available\nWarnings:\nWARNING: bad cookies were ignored"
    ));
}

#[test]
fn youtube_hosts_are_recognized() {
    assert!(is_youtube("https://www.youtube.com/watch?v=1"));
    assert!(is_youtube("https://music.youtube.com/watch?v=1"));
    assert!(is_youtube("https://youtu.be/abc"));
    assert!(is_youtube("https://www.youtube-nocookie.com/embed/abc"));
    assert!(!is_youtube("https://example.com/?next=youtube.com"));
    assert!(!is_youtube("https://notyoutube.com/x"));
    assert!(!is_youtube("not a url"));
}

#[test]
fn job_cookie_matches_the_most_specific_domain() {
    let cookies = vec![cookie("youtube", "a"), cookie("youtube.com", "b")];
    assert_eq!(
        matching_cookie(&cookies, "https://WWW.YOUTUBE.COM/watch")
            .unwrap()
            .content,
        "b"
    );
    assert_eq!(
        matching_cookie(&cookies, "https://youtube.de/1")
            .unwrap()
            .content,
        "a"
    );
    assert!(matching_cookie(&cookies, "https://vimeo.com/1").is_none());
    assert!(matching_cookie(&cookies, "https://evil.com/?x=youtube").is_none());
}

#[test]
fn site_args_match_host_not_arbitrary_substrings() {
    assert!(site_arg_matches("https://www.YouTube.com/watch?v=1", "WWW.youtube.com"));
    assert!(site_arg_matches("https://vimeo.com/123", "vimeo"));
    assert!(site_arg_matches("https://m.youtube.com/watch?v=1", "https://www.youtube.com/c/x"));
    assert!(site_arg_matches("http://127.0.0.1:8080/v.mp4", "127.0.0.1"));
    assert!(site_arg_matches("http://[::1]:8080/v.mp4", "[::1]"));
    assert!(!site_arg_matches("http://127.0.0.1:8080/v.mp4", "1"));
    assert!(!site_arg_matches("https://example.com/x", "com"));
    assert!(!site_arg_matches("https://example.com/?next=youtube.com", "youtube.com"));
    assert!(!site_arg_matches("https://notyoutube.com/watch?v=1", "youtube.com"));
    assert!(!site_arg_matches("https://example.com/x", ""));
}

#[test]
fn validates_urls_and_extracts_with_linkify() {
    let dom = parse_http_url("  https://sub.example.com/v  ").unwrap();
    assert_eq!(dom.domain(), Some("sub.example.com"));
    let ip = parse_http_url("http://127.0.0.1:8080/v").unwrap();
    assert_eq!(ip.domain(), None);
    assert_eq!(ip.host_str(), Some("127.0.0.1"));

    assert!(parse_http_url("https://").is_none());
    assert!(parse_http_url("http://foo bar/x").is_none());
    assert!(parse_http_url("https://example.com/\nline").is_none());
    assert!(parse_http_url("ftp://example.com/a").is_none());

    let text = "Check https://www.rust-lang.org/ or example.com/v, mail a@b.com, and https://www.rust-lang.org/";
    assert_eq!(
        extract_urls(text),
        vec!["https://www.rust-lang.org/", "https://example.com/v"]
    );
}

#[test]
fn recode_accepts_known_formats_and_drops_the_rest() {
    assert_eq!(recode_args("MP4"), Some(&["--recode-video", "mp4"][..]));
    assert_eq!(
        recode_args(" mp3 "),
        Some(&["-x", "--audio-format", "mp3", "--audio-quality", "0"][..])
    );
    assert!(recode_args("").is_none());
    assert!(recode_args("avi").is_none());
    assert!(recode_args("--exec").is_none());
}

#[test]
fn empty_domains_never_match() {
    assert!(matching_cookie(&[cookie("  ", "x")], "https://example.com").is_none());
}

#[test]
fn mtime_flags_follow_the_setting() {
    let flags = |preserve| {
        (
            mtime_flag(Backend::YtDlp, preserve),
            mtime_flag(Backend::GalleryDl, preserve),
        )
    };

    // Default: download time. yt-dlp already does that; gallery-dl needs `--no-mtime`.
    assert_eq!(flags(false), (None, Some("--no-mtime")));
    // Original date: the mirror image.
    assert_eq!(flags(true), (Some("--mtime"), None));
    // spotdl has no equivalent option in either mode.
    assert_eq!(mtime_flag(Backend::SpotDl, false), None);
    assert_eq!(mtime_flag(Backend::SpotDl, true), None);
}

#[test]
fn output_templates_cannot_escape_the_job_directory() {
    assert!(!contains_separator("%(title)s.%(ext)s"));
    assert!(!contains_separator(
        "%(uploader)s - %(title)s [%(id)s].%(ext)s"
    ));
    assert!(contains_separator("../../etc/cron.d/x"));
    assert!(contains_separator("%(title)s/%(id)s.%(ext)s"));
    assert!(contains_separator("..\\evil.%(ext)s"));
    assert!(contains_separator("C:evil.%(ext)s"));
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<CoreEvent>>,
}

impl RecordingSink {
    fn snapshot(&self) -> Vec<CoreEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl EventSink for RecordingSink {
    fn emit(&self, event: CoreEvent) {
        self.events.lock().unwrap().push(event);
    }
}

fn test_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "mm-download-test-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn engine_with_fake_ytdlp(root: &Path, sink: SharedEventSink, probe_sleep_secs: f32) -> Arc<Engine> {
    let config = root.join("config");
    let data = root.join("data");
    let overlay = root.join("overlay");
    let ytdlp_pkg = overlay.join("yt_dlp");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&ytdlp_pkg).unwrap();

    std::fs::write(ytdlp_pkg.join("__init__.py"), "__version__ = '2026.1.1'\n").unwrap();
    std::fs::write(
        ytdlp_pkg.join("__main__.py"),
        [
            "import sys, time".to_string(),
            "args = sys.argv[1:]".to_string(),
            "if '--version' in args:".to_string(),
            "    print('2026.1.1')".to_string(),
            "    sys.exit(0)".to_string(),
            "if '--no-download' in args:".to_string(),
            "    if '--print' in args and 'title' in args:".to_string(),
            format!("        time.sleep({probe_sleep_secs})"),
            "        print('title')".to_string(),
            "    sys.exit(0)".to_string(),
            "time.sleep(30)".to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();

    let python = which::which("python3").expect("python3 required for download tests");
    let runtime = Arc::new(ToolRuntime::new(RuntimeConfig {
        bundled_tools_dir: None,
        overlay_dir: Some(overlay),
        python_path: Some(python),
    }));
    Engine::new(runtime, config, data, Policy::desktop(), sink)
}

#[tokio::test]
async fn cancel_unknown_job_emits_no_events() {
    let root = test_temp_dir("cancel-unknown");
    let sink = Arc::new(RecordingSink::default());
    let engine = engine_with_fake_ytdlp(&root, sink.clone(), 0.0);

    engine.cancel("nonexistent").await.unwrap();
    assert!(sink.snapshot().is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cancel_active_download_twice_emits_cancelled_once() {
    let root = test_temp_dir("cancel-twice");
    let sink = Arc::new(RecordingSink::default());
    let engine = engine_with_fake_ytdlp(&root, sink.clone(), 0.0);
    let out_dir = root.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();

    let id = "job-cancel-twice".to_string();
    let job = tokio::spawn({
        let engine = engine.clone();
        let id = id.clone();
        async move {
            engine
                .run_job(DownloadRequest {
                    id,
                    url: "https://example.com/video".into(),
                    backend: Some(Backend::YtDlp),
                    base_dir: out_dir,
                    settings: None,
                    cookies: None,
                    overrides: None,
                })
                .await;
        }
    });

    // Wait until the child process is registered as active.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !engine.active_ids().iter().any(|active| active == &id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for active job"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let (r1, r2) = tokio::join!(engine.cancel(&id), engine.cancel(&id));
    r1.unwrap();
    r2.unwrap();
    job.await.unwrap();

    let events = sink.snapshot();
    let cancel_errors = events
        .iter()
        .filter(|e| matches!(e, CoreEvent::DownloadError { id: eid, value } if eid == &id && value.to_lowercase().contains("cancelled")))
        .count();
    let cancel_states = events
        .iter()
        .filter(|e| matches!(e, CoreEvent::DownloadState { id: eid, state: DownloadState::Cancelled } if eid == &id))
        .count();
    let finished = events
        .iter()
        .filter(|e| matches!(e, CoreEvent::DownloadFinished { id: eid, .. } if eid == &id))
        .count();

    assert_eq!(cancel_errors, 1, "events: {:?}", events);
    assert_eq!(cancel_states, 1, "events: {:?}", events);
    assert_eq!(finished, 0, "events: {:?}", events);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn cancel_in_flight_job_before_spawn_emits_once_and_aborts() {
    let root = test_temp_dir("cancel-inflight");
    let sink = Arc::new(RecordingSink::default());
    let engine = engine_with_fake_ytdlp(&root, sink.clone(), 1.0);
    let out_dir = root.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();

    let id = "job-cancel-inflight".to_string();
    let job = tokio::spawn({
        let engine = engine.clone();
        let id = id.clone();
        async move {
            engine
                .run_job(DownloadRequest {
                    id,
                    url: "https://example.com/video".into(),
                    backend: None,
                    base_dir: out_dir,
                    settings: None,
                    cookies: None,
                    overrides: None,
                })
                .await;
        }
    });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !engine.active_ids().iter().any(|active| active == &id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for in-flight job"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    engine.cancel(&id).await.unwrap();
    engine.cancel(&id).await.unwrap();
    job.await.unwrap();

    let events = sink.snapshot();
    let cancel_errors = events
        .iter()
        .filter(|e| matches!(e, CoreEvent::DownloadError { id: eid, value } if eid == &id && value.to_lowercase().contains("cancelled")))
        .count();
    let cancel_states = events
        .iter()
        .filter(|e| matches!(e, CoreEvent::DownloadState { id: eid, state: DownloadState::Cancelled } if eid == &id))
        .count();
    let started = events
        .iter()
        .filter(|e| matches!(e, CoreEvent::DownloadStarted { id: eid } if eid == &id))
        .count();
    let finished = events
        .iter()
        .filter(|e| matches!(e, CoreEvent::DownloadFinished { id: eid, .. } if eid == &id))
        .count();

    assert_eq!(cancel_errors, 1, "events: {:?}", events);
    assert_eq!(cancel_states, 1, "events: {:?}", events);
    assert_eq!(started, 0, "events: {:?}", events);
    assert_eq!(finished, 0, "events: {:?}", events);

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn skipped_non_original_emits_state_finished_without_download_finished() {
    let root = test_temp_dir("skip-non-original");
    let sink = Arc::new(RecordingSink::default());
    let engine = engine_with_fake_ytdlp(&root, sink.clone(), 0.0);
    let out_dir = root.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();

    let id = "job-skip".to_string();
    engine
        .run_job(DownloadRequest {
            id: id.clone(),
            url: "https://didg.example/ls.i/sample".into(),
            backend: None,
            base_dir: out_dir,
            settings: None,
            cookies: None,
            overrides: None,
        })
        .await;

    let events = sink.snapshot();
    assert!(
        events.iter().any(|e| matches!(
            e,
            CoreEvent::DownloadState {
                id: eid,
                state: DownloadState::Finished
            } if eid == &id
        )),
        "expected DownloadState::Finished, got {:?}",
        events
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, CoreEvent::DownloadFinished { id: eid, .. } if eid == &id)),
        "did not expect DownloadFinished, got {:?}",
        events
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn pause_then_immediate_resume_keeps_job_cancellable() {
    let root = test_temp_dir("pause-resume-cancel");
    let sink = Arc::new(RecordingSink::default());
    let engine = engine_with_fake_ytdlp(&root, sink.clone(), 0.5);
    let out_dir = root.join("downloads");
    std::fs::create_dir_all(&out_dir).unwrap();

    let id = "job-pause-resume".to_string();
    let req = DownloadRequest {
        id: id.clone(),
        url: "https://example.com/video".into(),
        backend: Some(Backend::YtDlp),
        base_dir: out_dir.clone(),
        settings: None,
        cookies: None,
        overrides: None,
    };
    let first = tokio::spawn({
        let engine = engine.clone();
        let req = req.clone();
        async move { engine.run_job(req).await }
    });

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !engine.active_ids().iter().any(|active| active == &id) {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    while engine.pause(&id).await.is_err() {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let resumed = tokio::spawn({
        let engine = engine.clone();
        async move {
            engine
                .run_job(DownloadRequest {
                    backend: None,
                    ..req
                })
                .await;
        }
    });

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(
        engine.active_ids().iter().any(|active| active == &id),
        "resumed job dropped from active_ids"
    );
    engine.cancel(&id).await.unwrap();

    first.await.unwrap();
    resumed.await.unwrap();

    let events = sink.snapshot();
    assert!(
        events.iter().any(|e| matches!(
            e,
            CoreEvent::DownloadState {
                id: eid,
                state: DownloadState::Cancelled
            } if eid == &id
        )),
        "expected Cancelled event, got {:?}",
        events
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn non_youtube_gets_ytdlp_options_and_youtube_skips_probe() {
    let root = test_temp_dir("ytdlp-args-probe");
    let config = root.join("config");
    let data = root.join("data");
    let overlay = root.join("overlay");
    let pkg = overlay.join("yt_dlp");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&pkg).unwrap();

    let log = root.join("calls.log");
    std::fs::write(pkg.join("__init__.py"), "__version__ = '2026.1.1'\n").unwrap();
    std::fs::write(
        pkg.join("__main__.py"),
        [
            "import pathlib, sys".to_string(),
            "args = sys.argv[1:]".to_string(),
            "if '--version' in args:".to_string(),
            "    print('2026.1.1')".to_string(),
            "    sys.exit(0)".to_string(),
            format!("with open({log:?}, 'a') as f:"),
            "    f.write(' '.join(args) + '\\n')".to_string(),
            "if '--no-download' in args:".to_string(),
            "    print('title')".to_string(),
            "    sys.exit(0)".to_string(),
            "p = pathlib.Path('out.mp4')".to_string(),
            "p.write_bytes(b'ok')".to_string(),
            "print(str(p.resolve()))".to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();

    let python = which::which("python3").unwrap();
    let rt = Arc::new(ToolRuntime::new(RuntimeConfig {
        bundled_tools_dir: None,
        overlay_dir: Some(overlay),
        python_path: Some(python),
    }));
    let sink = Arc::new(RecordingSink::default());
    let eng = Engine::new(rt, config, data, Policy::desktop(), sink.clone());
    let cfg = Settings {
        yt_format: "bestvideo+bestaudio".into(),
        yt_restrict_filenames: true,
        ..Default::default()
    };
    eng.save_settings(&cfg).unwrap();
    assert_eq!(eng.settings().yt_format, "bestvideo+bestaudio");

    let out = root.join("downloads");
    std::fs::create_dir_all(&out).unwrap();
    eng.run_job(DownloadRequest {
        id: "yt-1".into(),
        url: "https://www.youtube.com/watch?v=abc".into(),
        backend: None,
        base_dir: out.clone(),
        settings: None,
        cookies: None,
        overrides: None,
    })
    .await;
    eng.run_job(DownloadRequest {
        id: "vm-1".into(),
        url: "https://vimeo.com/12345".into(),
        backend: Some(Backend::YtDlp),
        base_dir: out,
        settings: None,
        cookies: None,
        overrides: None,
    })
    .await;

    let calls: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(calls.len(), 2, "expected no extra probe call: {calls:?}");
    assert!(calls[1].contains("-f bestvideo+bestaudio"));
    assert!(calls[1].contains("--restrict-filenames"));

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn spotdl_staging_isolates_concurrent_outputs() {
    let root = test_temp_dir("spotdl-iso");
    let config = root.join("config");
    let data = root.join("data");
    let overlay = root.join("overlay");
    let pkg = overlay.join("spotdl");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&pkg).unwrap();

    std::fs::write(pkg.join("__init__.py"), "__version__ = '4.2.0'\n").unwrap();
    std::fs::write(
        pkg.join("__main__.py"),
        [
            "import pathlib, sys",
            "if '--version' in sys.argv:",
            "    print('4.2.0')",
            "    sys.exit(0)",
            "d = pathlib.Path('Playlist')",
            "d.mkdir(exist_ok=True)",
            "(d / 'track.mp3').write_bytes(b'audio')",
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();

    let python = which::which("python3").unwrap();
    let rt = Arc::new(ToolRuntime::new(RuntimeConfig {
        bundled_tools_dir: None,
        overlay_dir: Some(overlay),
        python_path: Some(python),
    }));
    let sink = Arc::new(RecordingSink::default());
    let eng = Engine::new(rt, config, data, Policy::desktop(), sink.clone());
    let out = root.join("downloads");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("other-job.mp4"), b"video").unwrap();

    eng.run_job(DownloadRequest {
        id: "sp-1".into(),
        url: "https://open.spotify.com/track/1".into(),
        backend: Some(Backend::SpotDl),
        base_dir: out.clone(),
        settings: None,
        cookies: None,
        overrides: None,
    })
    .await;

    let events = sink.snapshot();
    let finished = events.iter().find_map(|e| match e {
        CoreEvent::DownloadFinished { id, files } if id == "sp-1" => Some(files.clone()),
        _ => None,
    });
    assert_eq!(finished, Some(vec!["Playlist/track.mp3".to_string()]));
    assert!(out.join("Playlist/track.mp3").is_file());

    let _ = std::fs::remove_dir_all(&root);
}
