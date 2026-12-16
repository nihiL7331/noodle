mod appearance;
mod auth;
mod cache;
mod config;
mod dates;
mod downloads;
mod fake;
mod model;
mod moodle;
mod paths;
mod preview;
mod session;
mod settings;
mod state;
mod tui;

use std::{
    env,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    process::{Command, ExitCode, Stdio},
    time::Duration,
};

use config::Config;
use moodle::MoodleClient;
use session::Session;

const USAGE: &str = "\
noodle — terminal client for Moodle

USAGE:
    noodle [--fake]                     Launch the TUI (or offline demo with --fake)
    noodle auth [URL] [OPTIONS]         Sign in to a Moodle instance
    noodle status [--verify]            Show current session and config status
    noodle logout                       Remove saved Moodle session
    noodle config download-dir [PATH]   Show or set the app-wide download directory
    noodle config course-dir <COURSE> [PATH]
                                        Show or set a per-course download directory
    noodle preview <IMAGE>              Preview a local image in the terminal
    noodle --help | --version

AUTH OPTIONS:
    --password       Use username/password login (login/token.php) instead of SSO
    --manual         Paste the redirect URL or wstoken manually instead of automatic browser callback
    --no-browser     Print the SSO launch URL without opening a browser

CONFIG OPTIONS:
    --reset          Reset a download directory back to its default path
";

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(first) = args.first().map(String::as_str) else {
        return run_tui(false).await;
    };

    match first {
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("noodle {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "--fake" => {
            if args.len() > 1 {
                return Err(format!("unexpected argument after `--fake`: {}", args[1]));
            }
            run_tui(true).await
        }
        "auth" => run_auth(&args[1..]).await,
        "auth-callback" => run_auth_callback(&args[1..]),
        "status" => run_status(&args[1..]).await,
        "logout" => run_logout(&args[1..]),
        "config" => run_config(&args[1..]),
        "preview" => {
            let Some(path) = args.get(1) else {
                return Err("usage: noodle preview <IMAGE>".into());
            };
            preview::run_cli_preview(std::path::Path::new(path))
        }
        other => Err(format!(
            "unknown command '{other}' (run `noodle --help` for usage)"
        )),
    }
}

async fn run_tui(fake: bool) -> Result<(), String> {
    let config = Config::load().map_err(|err| err.to_string())?;
    let app = if fake {
        tui::App::from_demo(fake::demo_data(), config)
    } else {
        let local_state = state::LocalState::load().map_err(|err| err.to_string())?;
        let session = match Session::load().map_err(|err| err.to_string())? {
            Some(session) => session,
            None => {
                if io::stdin().is_terminal() && io::stdout().is_terminal() {
                    println!(
                        "Not signed in yet — starting Moodle sign-in (or run `noodle --fake` for demo mode).\n"
                    );
                    authenticate(AuthOptions::default()).await?
                } else {
                    return Err(
                        "not signed in — run `noodle auth <moodle-url>` or try `noodle --fake`"
                            .into(),
                    );
                }
            }
        };
        let disk_cache = cache::DiskCache::load(&session.base_url, session.user_id);
        tui::App::from_live(session, config, local_state, disk_cache)?
    };
    tui::run(app).await
}

#[derive(Default)]
struct AuthOptions {
    url_arg: Option<String>,
    use_password: bool,
    use_manual: bool,
    no_browser: bool,
}

async fn run_auth(args: &[String]) -> Result<(), String> {
    let mut options = AuthOptions::default();

    for arg in args {
        match arg.as_str() {
            "--password" => options.use_password = true,
            "--manual" => options.use_manual = true,
            "--no-browser" => options.no_browser = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag for `auth`: {flag}"));
            }
            value => {
                if options.url_arg.is_some() {
                    return Err(format!("unexpected extra argument: {value}"));
                }
                options.url_arg = Some(value.to_owned());
            }
        }
    }

    authenticate(options).await.map(|_| ())
}

fn run_auth_callback(args: &[String]) -> Result<(), String> {
    let [callback_url] = args else {
        return Err("usage: noodle auth-callback <CALLBACK_URL>".into());
    };
    auth::send_callback(callback_url)
}

async fn authenticate(mut options: AuthOptions) -> Result<Session, String> {
    let existing_url = Session::load()
        .ok()
        .flatten()
        .map(|session| session.base_url);

    let raw_url = match options.url_arg {
        Some(url) => url,
        None => {
            let prompt = match &existing_url {
                Some(default_url) => format!("Moodle URL [{default_url}]: "),
                None => "Moodle URL (e.g. skos.ii.uni.wroc.pl): ".to_owned(),
            };
            let input = prompt_line(&prompt)?;
            if input.is_empty() {
                existing_url.ok_or_else(|| "Moodle URL is required".to_owned())?
            } else {
                input
            }
        }
    };

    let mut base_url = moodle::normalize_base_url(&raw_url).map_err(|err| err.to_string())?;
    let mut public_launch_url: Option<String> = None;

    if let Ok(cfg) = moodle::fetch_public_config(&base_url).await {
        if cfg.mobile_webservices_disabled() {
            return Err(format!(
                "Moodle Mobile web services are disabled on {base_url}"
            ));
        }
        if let Some(canonical) = cfg.canonical_base_url() {
            base_url = canonical;
        }
        public_launch_url = cfg
            .launchurl
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(str::to_owned);
        if !options.use_password && !options.use_manual && cfg.prefers_password_login() {
            println!("Site uses Moodle username/password login — switching to credential prompt.");
            options.use_password = true;
        }
    }

    let parsed_token = if options.use_password {
        let username = prompt_line("Username: ")?;
        if username.is_empty() {
            return Err("username cannot be empty".into());
        }
        let password =
            rpassword::prompt_password("Password (hidden): ").map_err(|err| err.to_string())?;
        if password.is_empty() {
            return Err("password cannot be empty".into());
        }
        println!("Requesting token from {base_url}...");
        moodle::login_with_password(&base_url, &username, &password)
            .await
            .map_err(|err| err.to_string())?
    } else {
        let passport = moodle::generate_passport();
        let auto_token = if !options.use_manual {
            match auth::ensure_scheme_handler_registered() {
                Ok(()) => match auth::CallbackListener::bind() {
                    Ok(listener) => {
                        let launch_url = moodle::build_sso_launch_url_with_options(
                            &base_url,
                            public_launch_url.as_deref(),
                            &passport,
                            moodle::DEFAULT_SSO_URL_SCHEME,
                        )
                        .map_err(|err| err.to_string())?;

                        println!("SSO launch URL:\n  {launch_url}\n");
                        if !options.no_browser {
                            match open_in_browser(&launch_url) {
                                Ok(()) => println!("Opened launch URL in your browser."),
                                Err(err) => println!(
                                    "Could not open browser automatically ({err}); open the URL above manually."
                                ),
                            }
                        }
                        println!("Waiting for browser sign-in to complete (Ctrl+C to cancel)...");
                        println!(
                            "If your browser does not redirect back automatically, re-run with `noodle auth --manual`."
                        );

                        let callback_url =
                            listener.wait_for_callback(Duration::from_secs(300)).await?;
                        println!("Received sign-in callback from browser.");
                        Some(
                            moodle::parse_token_input(&callback_url)
                                .map_err(|err| err.to_string())?,
                        )
                    }
                    Err(err) => {
                        println!(
                            "Could not start automatic callback listener ({err}); falling back to manual token paste.\n"
                        );
                        None
                    }
                },
                Err(err) => {
                    println!(
                        "Could not enable automatic browser callback ({err}); falling back to manual token paste.\n"
                    );
                    None
                }
            }
        } else {
            None
        };

        if let Some(token) = auto_token {
            token
        } else {
            let launch_url = moodle::build_sso_launch_url_with_options(
                &base_url,
                public_launch_url.as_deref(),
                &passport,
                "moodlemobile",
            )
            .map_err(|err| err.to_string())?;

            println!("SSO launch URL:\n  {launch_url}\n");
            if !options.no_browser {
                match open_in_browser(&launch_url) {
                    Ok(()) => println!("Opened launch URL in your browser."),
                    Err(err) => println!(
                        "Could not open browser automatically ({err}); open the URL above manually."
                    ),
                }
            }
            println!(
                "Complete sign-in in your browser, then copy the `moodlemobile://token=...` redirect URL"
            );
            println!(
                "(from your browser's DevTools Network/Console or address bar) or a raw wstoken.\n"
            );

            let raw_token = rpassword::prompt_password(
                "Paste moodlemobile://token=... URL or wstoken (hidden): ",
            )
            .map_err(|err| err.to_string())?;
            moodle::parse_token_input(&raw_token).map_err(|err| err.to_string())?
        }
    };

    println!("Verifying token with {base_url}...");
    let client =
        MoodleClient::new(&base_url, &parsed_token.wstoken).map_err(|err| err.to_string())?;
    let info = client
        .get_site_info()
        .await
        .map_err(|err| err.to_string())?;

    let canonical_base = if !info.siteurl.is_empty() {
        moodle::normalize_base_url(&info.siteurl).unwrap_or_else(|_| client.base_url().to_owned())
    } else {
        client.base_url().to_owned()
    };

    let session = Session {
        base_url: canonical_base,
        wstoken: parsed_token.wstoken,
        privatetoken: parsed_token.privatetoken,
        user_id: info.userid,
        username: info.username,
        fullname: info.fullname,
        site_name: info.sitename,
        moodle_release: info.release,
    };
    session.save().map_err(|err| err.to_string())?;

    println!("\nSigned in successfully!");
    println!("  Site:     {} ({})", session.site_name, session.base_url);
    println!("  User:     {} ({})", session.fullname, session.username);
    if let Some(release) = &session.moodle_release {
        println!("  Moodle:   {release}");
    }
    if let Some(path) = paths::session_path() {
        println!("  Session:  {}", path.display());
    }
    Ok(session)
}

async fn run_status(args: &[String]) -> Result<(), String> {
    let mut verify = false;
    for arg in args {
        match arg.as_str() {
            "--verify" => verify = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            flag => return Err(format!("unknown argument for `status`: {flag}")),
        }
    }

    let config = Config::load().map_err(|err| err.to_string())?;
    let download_dir = config
        .resolved_download_dir()
        .map_err(|err| err.to_string())?;

    match Session::load().map_err(|err| err.to_string())? {
        Some(session) => {
            println!("Session:       signed in");
            println!(
                "Site:          {} ({})",
                session.site_name, session.base_url
            );
            println!("User:          {} ({})", session.fullname, session.username);
            if let Some(release) = &session.moodle_release {
                println!("Moodle:        {release}");
            }
            if verify {
                let client = MoodleClient::new(&session.base_url, &session.wstoken)
                    .map_err(|err| err.to_string())?;
                match client.get_site_info().await {
                    Ok(info) => println!("Token check:   valid ({})", info.fullname),
                    Err(err) => return Err(format!("token verification failed: {err}")),
                }
            }
        }
        None => {
            println!("Session:       not signed in (run `noodle auth <url>`)");
        }
    }

    println!("Download dir:  {}", download_dir.display());
    if let Some(path) = paths::config_path() {
        println!("Config file:   {}", path.display());
    }
    if let Some(path) = paths::session_path() {
        println!("Session file:  {}", path.display());
    }
    Ok(())
}

fn run_logout(args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return Err(format!("unexpected argument for `logout`: {}", args[0]));
    }
    if Session::remove().map_err(|err| err.to_string())? {
        println!("Removed saved Moodle session.");
    } else {
        println!("No saved Moodle session found.");
    }
    Ok(())
}

fn run_config(args: &[String]) -> Result<(), String> {
    let Some(setting) = args.first().map(String::as_str) else {
        return Err(
            "usage: noodle config download-dir [PATH | --reset] | course-dir <COURSE> [PATH | --reset]"
                .into(),
        );
    };

    match setting {
        "download-dir" => {
            let mut config = Config::load().map_err(|err| err.to_string())?;
            match args.get(1).map(String::as_str) {
                None => {
                    let resolved = config
                        .resolved_download_dir()
                        .map_err(|err| err.to_string())?;
                    println!("{}", resolved.display());
                }
                Some("--reset") => {
                    config.download_dir = None;
                    config.save().map_err(|err| err.to_string())?;
                    let resolved = config
                        .resolved_download_dir()
                        .map_err(|err| err.to_string())?;
                    println!("Reset app download directory to {}", resolved.display());
                }
                Some(path) => {
                    config.download_dir = Some(path.to_owned());
                    config.save().map_err(|err| err.to_string())?;
                    let resolved = config
                        .resolved_download_dir()
                        .map_err(|err| err.to_string())?;
                    println!("Set app download directory to {}", resolved.display());
                }
            }
            Ok(())
        }
        "course-dir" => {
            let Some(spec) = args.get(1).map(String::as_str) else {
                return Err("usage: noodle config course-dir <COURSE> [PATH | --reset]".into());
            };
            let (course_id, label) = resolve_course_spec(spec)?;
            let default_course_dir = |config: &Config| -> Result<PathBuf, String> {
                let base = config
                    .resolved_download_dir()
                    .map_err(|err| err.to_string())?;
                let folder = label
                    .clone()
                    .unwrap_or_else(|| format!("course-{course_id}"));
                Ok(base.join(downloads::sanitize_segment(&folder)))
            };
            let mut config = Config::load().map_err(|err| err.to_string())?;
            let course_label = label
                .as_deref()
                .map(|name| format!("{name} (#{course_id})"))
                .unwrap_or_else(|| format!("#{course_id}"));
            match args.get(2).map(String::as_str) {
                None => {
                    if let Some(custom) = config.course_download_dir_override(course_id) {
                        println!("{}", paths::expand_tilde(custom).display());
                    } else {
                        println!("{}", default_course_dir(&config)?.display());
                    }
                }
                Some("--reset") => {
                    config.set_course_download_dir(course_id, None);
                    config.save().map_err(|err| err.to_string())?;
                    let resolved = default_course_dir(&config)?;
                    println!(
                        "Reset course directory for {course_label} to {}",
                        resolved.display()
                    );
                }
                Some(path) => {
                    config.set_course_download_dir(course_id, Some(path));
                    config.save().map_err(|err| err.to_string())?;
                    println!(
                        "Set course directory for {course_label} to {}",
                        paths::expand_tilde(path).display()
                    );
                }
            }
            Ok(())
        }
        other => Err(format!(
            "unknown config key '{other}' (supported: download-dir, course-dir)"
        )),
    }
}

fn resolve_course_spec(spec: &str) -> Result<(u64, Option<String>), String> {
    if let Ok(id) = spec.parse::<u64>() {
        let label = Session::load()
            .ok()
            .flatten()
            .and_then(|session| {
                let cache = cache::DiskCache::load(&session.base_url, session.user_id);
                cache
                    .courses
                    .into_iter()
                    .find(|course| course.id == id)
                    .map(|course| course.shortname)
            })
            .filter(|name| !name.trim().is_empty());
        return Ok((id, label));
    }
    let Some(session) = Session::load().map_err(|err| err.to_string())? else {
        return Err("sign in with `noodle auth` first to look up courses by shortname".into());
    };
    let disk = cache::DiskCache::load(&session.base_url, session.user_id);
    let course = disk
        .courses
        .iter()
        .find(|course| {
            course.shortname.eq_ignore_ascii_case(spec)
                || course.fullname.eq_ignore_ascii_case(spec)
        })
        .ok_or_else(|| {
            format!(
                "course '{spec}' not found in cache (use a numeric course id or launch Noodle to refresh)"
            )
        })?;
    Ok((course.id, Some(course.shortname.clone())))
}

fn prompt_line(prompt: &str) -> Result<String, String> {
    print!("{prompt}");
    io::stdout().flush().map_err(|err| err.to_string())?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .map_err(|err| err.to_string())?;
    Ok(line.trim().to_owned())
}

fn open_in_browser(url: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let launcher = "open";
    #[cfg(not(target_os = "macos"))]
    let launcher = "xdg-open";

    Command::new(launcher)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}
