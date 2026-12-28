//! The terminal UI: log in, search, pick files or folders, watch downloads.

mod app;
mod buddies;
mod chat;
mod help;
mod input;
mod login;
mod notify;
pub mod remote;
mod results;
mod settings;
mod transfers;
mod ui;
mod uploads;
mod wishlist;

use std::pin::Pin;
use std::time::{Duration, Instant};

use crabseek_net::{Client, Event};
use crossterm::event::{
    Event as TermEvent, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use futures::{Stream, StreamExt};
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::sync::mpsc;

use crate::config::{self, Config};
use app::App;
use login::{LoginAction, LoginForm};

/// Redraw at least this often so timers and speeds stay current.
const TICK: Duration = Duration::from_millis(500);

/// Background events are drawn at most this often, so a stream of
/// progress updates and search results does not redraw for each one.
/// Keys are drawn at once.
const FRAME: Duration = Duration::from_millis(33);

/// Changed lists are saved at most this often. Each save syncs the file
/// to disk on the UI task, which a slow disk would feel on every key; a
/// crash loses at most this much. Quitting saves at once.
const SAVE_EVERY: Duration = Duration::from_secs(5);

/// Events handled in one go at most, so a flood of search results cannot
/// hold back drawing and keys. The rest wait for the next pass.
const MAX_EVENTS_PER_DRAW: usize = 500;

/// What drives the UI: terminal events, or (in background mode) requests
/// from the attach protocol.
pub enum Input {
    Term(TermEvent),
    /// A terminal (re)attached: repaint everything.
    Redraw,
    /// Quit for good (`crabseek stop`, SIGTERM).
    Stop,
}

pub type InputStream = Pin<Box<dyn Stream<Item = std::io::Result<Input>> + Send>>;

/// Where the UI runs: the local terminal, or a background process that a
/// terminal attaches to.
pub trait Host {
    /// Lets the current terminal go; the UI keeps running without one.
    fn detach(&mut self);
}

/// The local terminal; there is nothing to detach from.
struct LocalHost;

impl Host for LocalHost {
    fn detach(&mut self) {}
}

/// The UI in this terminal, in this process (background mode off).
pub async fn run(cfg: Config) -> anyhow::Result<()> {
    let mut terminal = ratatui::init();
    let input: InputStream = Box::pin(EventStream::new().map(|e| e.map(Input::Term)));
    let result = login_then_run(&mut terminal, input, &mut LocalHost, false, cfg).await;
    ratatui::restore();
    result
}

enum Next {
    Key(KeyEvent),
    Redraw,
    End,
}

/// The next key press, repaint request or end of input.
async fn next_input(input: &mut InputStream) -> anyhow::Result<Next> {
    loop {
        match input.next().await {
            Some(Ok(Input::Term(TermEvent::Key(key)))) if key.kind == KeyEventKind::Press => {
                return Ok(Next::Key(key));
            }
            Some(Ok(Input::Redraw)) => return Ok(Next::Redraw),
            Some(Ok(Input::Stop)) | None => return Ok(Next::End),
            Some(Ok(Input::Term(_))) => {}
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

/// Logs in with the saved credentials (showing only a small "connecting"
/// box), or asks for them when there are none or the server rejects them.
/// Credentials typed into the form are saved only after the server
/// accepted them; the config file and its folder are created then.
pub async fn login_then_run<B>(
    terminal: &mut Terminal<B>,
    mut input: InputStream,
    host: &mut dyn Host,
    background: bool,
    mut cfg: Config,
) -> anyhow::Result<()>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
{
    enum Screen {
        Form,
        /// Saved credentials: connecting, or a non-credential error.
        Splash(Option<String>),
    }

    let config_path = config::display_path(&config::path()?);
    let mut form = LoginForm::new(cfg.username.clone());
    let mut from_form = false;
    let mut attempt = cfg.has_credentials();
    let mut screen = if attempt {
        Screen::Splash(None)
    } else {
        Screen::Form
    };

    loop {
        if attempt {
            attempt = false;
            form.busy = from_form;
            let mut start = Box::pin(Client::start(cfg.client_config()?));
            let result = loop {
                terminal.draw(|f| match screen {
                    Screen::Form => login::render(f, &form, &config_path),
                    Screen::Splash(_) => login::render_splash(f, &cfg.username, None),
                })?;
                tokio::select! {
                    result = &mut start => break result,
                    next = next_input(&mut input) => match next? {
                        Next::Key(key) if is_quit(key) => return Ok(()),
                        Next::Key(_) => {}
                        Next::Redraw => terminal.clear()?,
                        Next::End => return Ok(()),
                    },
                }
            };
            match result {
                Ok((client, _info, events)) => {
                    if from_form {
                        config::save_credentials(&cfg.username, &cfg.password)?;
                    }
                    let downloads_path = config::downloads_path()?;
                    let saved = crate::persist::load(&downloads_path);
                    let buddies_path = config::buddies_path()?;
                    let buddies = crate::persist::load_buddies(&buddies_path);
                    let mut app = App::new(
                        client,
                        cfg.username.clone(),
                        &cfg,
                        saved,
                        Some(downloads_path),
                    )?
                    .with_buddies(buddies, Some(buddies_path))
                    .with_chats(
                        chat::load(&config::chats_path()?),
                        Some(config::chats_path()?),
                    )
                    .with_wishlist(
                        crate::persist::load_wishlist(&config::wishlist_path()?),
                        Some(config::wishlist_path()?),
                    );
                    app.background = background;
                    return event_loop(terminal, &mut input, host, app, events).await;
                }
                Err(e) => {
                    tracing::warn!(%e, "login failed");
                    if from_form || login::is_credential_error(&e) {
                        form.failed(login::explain(&e));
                        screen = Screen::Form;
                    } else {
                        screen = Screen::Splash(Some(login::explain(&e)));
                    }
                }
            }
        }

        terminal.draw(|f| match &screen {
            Screen::Form => login::render(f, &form, &config_path),
            Screen::Splash(error) => login::render_splash(f, &cfg.username, error.as_deref()),
        })?;
        let key = match next_input(&mut input).await? {
            Next::Key(key) => key,
            Next::Redraw => {
                terminal.clear()?;
                continue;
            }
            Next::End => return Ok(()),
        };
        match screen {
            Screen::Form => match form.on_key(key) {
                LoginAction::Submit { username, password } => {
                    cfg.username = username;
                    cfg.password = password;
                    from_form = true;
                    attempt = true;
                }
                LoginAction::Quit => return Ok(()),
                LoginAction::None => {}
            },
            Screen::Splash(_) if is_quit(key) || key.code == KeyCode::Char('q') => return Ok(()),
            Screen::Splash(_) => {
                if matches!(key.code, KeyCode::Char('r') | KeyCode::Enter) {
                    screen = Screen::Splash(None);
                    attempt = true;
                }
            }
        }
    }
}

fn is_quit(key: KeyEvent) -> bool {
    key.code == KeyCode::Esc
        || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
}

async fn event_loop<B>(
    terminal: &mut Terminal<B>,
    input: &mut InputStream,
    host: &mut dyn Host,
    mut app: App,
    mut events: mpsc::UnboundedReceiver<Event>,
) -> anyhow::Result<()>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
{
    let mut tick = tokio::time::interval(TICK);
    let mut last_save = Instant::now();
    let mut client_alive = true;
    let mut changed = true;
    let mut next_frame = tokio::time::Instant::now();

    while !app.quit {
        if changed && tokio::time::Instant::now() >= next_frame {
            terminal.draw(|frame| ui::render(frame, &mut app))?;
            changed = false;
            next_frame = tokio::time::Instant::now() + FRAME;
        }
        tokio::select! {
            next = next_input(input) => {
                match next? {
                    Next::Key(key) => {
                        app.on_key(key);
                        if app.detach {
                            app.detach = false;
                            host.detach();
                        }
                    }
                    Next::Redraw => terminal.clear()?,
                    Next::End => break,
                }
                changed = true;
                next_frame = tokio::time::Instant::now();
            },
            event = events.recv(), if client_alive => {
                match event {
                    Some(event) => {
                        app.on_event(event);
                        drain_burst(&mut app, &mut events);
                    }
                    None => client_alive = false,
                }
                changed = true;
            },
            _ = tick.tick() => {
                app.tick();
                if last_save.elapsed() >= SAVE_EVERY {
                    app.persist();
                    last_save = Instant::now();
                }
                changed = true;
            }
            _ = tokio::time::sleep_until(next_frame), if changed => {}
        }
    }
    app.persist();
    Ok(())
}

/// Search results arrive in bursts; handles up to [`MAX_EVENTS_PER_DRAW`]
/// queued events so the burst is drawn once. Returns how many it handled.
fn drain_burst(app: &mut App, events: &mut mpsc::UnboundedReceiver<Event>) -> usize {
    for handled in 0..MAX_EVENTS_PER_DRAW {
        let Ok(event) = events.try_recv() else {
            return handled;
        };
        app.on_event(event);
    }
    MAX_EVENTS_PER_DRAW
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crabseek_net::DownloadState;
    use crabseek_proto::search::{SearchFile, SearchResponse};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::app::{ActiveSearch, Focus, Tab};
    use super::chat;
    use super::*;
    use crate::config::Config;

    fn app_with_results() -> App {
        let mut app = App::new(
            Client::offline(),
            "me".into(),
            &Config::default(),
            vec![],
            None,
        )
        .unwrap();
        app.search = Some(ActiveSearch {
            token: 1,
            query: "boards of canada".into(),
            started: std::time::Instant::now(),
        });
        app.input.set("boards of canada");
        app.focus = Focus::List;
        let files = (1..=3)
            .map(|i| SearchFile {
                filename: format!("@@x\\Music\\Boards of Canada\\Geogaddi\\0{i} - Track.flac"),
                size: 30_000_000,
                extension: "flac".into(),
                attributes: vec![(1, 200), (4, 44100), (5, 16)],
            })
            .collect();
        app.on_event(Event::SearchResult(SearchResponse {
            username: "alice".into(),
            token: 1,
            files,
            slot_free: true,
            avg_speed: 5_000_000,
            queue_length: 0,
            private_files: vec![],
        }));
        app
    }

    #[test]
    fn a_flood_of_events_is_drained_in_slices() {
        let mut app = app_with_results();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let flood = 2_000;
        for _ in 0..flood {
            tx.send(Event::SearchResult(SearchResponse {
                username: "bob".into(),
                token: 99,
                files: vec![],
                slot_free: true,
                avg_speed: 0,
                queue_length: 0,
                private_files: vec![],
            }))
            .unwrap();
        }
        let first = drain_burst(&mut app, &mut rx);
        assert!(first < flood, "one pass handled the whole flood");
        let mut total = first;
        loop {
            match drain_burst(&mut app, &mut rx) {
                0 => break,
                n => total += n,
            }
        }
        assert_eq!(total, flood);
    }

    fn draw(app: &mut App) -> String {
        draw_at(app, 110, 16)
    }

    fn draw_at(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui::render(f, app)).unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_search_results() {
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Enter));
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("▾ Boards of Canada\\Geogaddi  (3)"));
        assert!(screen.contains("02 - Track.flac"));
        assert!(screen.contains("FLAC 16/44.1"));
        let user = screen.lines().find(|l| l.contains("▾ alice")).unwrap();
        assert!(user.contains("free  5.0 MB/s"));
    }

    /// Eight numbered tabs need about 88 columns; below that the numbers
    /// go (the keys still work) so every tab stays visible.
    #[test]
    fn every_tab_is_visible_at_80_columns() {
        let mut app = app_with_results();
        let wide = draw_at(&mut app, 110, 16);
        assert!(wide.lines().next().unwrap().contains("8 Settings"));
        for width in [72, 80, 87] {
            let top = draw_at(&mut app, width, 16)
                .lines()
                .next()
                .unwrap()
                .to_owned();
            for tab in Tab::ORDER {
                assert!(top.contains(tab.label()), "{width} columns: {top}");
            }
        }
    }

    #[test]
    fn search_results_stay_readable_at_80_columns() {
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Enter));
        let screen = draw_at(&mut app, 80, 16);
        println!("{screen}");
        assert!(screen.contains("▾ Boards of Canada\\Geogaddi  (3)"));
        assert!(screen.contains("01 - Track.flac"));
        // The whole file quality, length included.
        assert!(screen.contains("16/44.1 ~1200k 3:20"));
    }

    /// The cursor's column after drawing the search box with `query`.
    fn search_cursor(query: &str) -> (u16, String) {
        let mut app = app_with_results();
        app.focus = Focus::Input;
        app.input.set(query);
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        terminal.draw(|f| ui::render(f, &mut app)).unwrap();
        let x = terminal.get_cursor_position().unwrap().x;
        let buf = terminal.backend().buffer();
        // The search box's text row: its first line under the header.
        let row = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .find(|l| l.starts_with('│'))
            .unwrap();
        (x, row)
    }

    #[test]
    fn search_cursor_counts_display_width_and_scrolls() {
        // Three wide characters take as many columns as six narrow ones.
        assert_eq!(search_cursor("日本語").0, search_cursor("abcdef").0);
        // A query wider than the box shows its end, cursor inside the box.
        let long = format!("{}END", "x".repeat(60));
        let (x, row) = search_cursor(&long);
        assert!(x < 39, "cursor at {x}, past the border");
        assert!(row.contains("END"), "{row}");
    }

    #[test]
    fn search_box_cursor_moves_and_the_view_follows_it() {
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Char('s')));
        app.input.set(format!("START {} END", "x".repeat(60)));
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        let mut search_box = |app: &mut App| {
            terminal.draw(|f| ui::render(f, app)).unwrap();
            let x = terminal.get_cursor_position().unwrap().x;
            let buf = terminal.backend().buffer();
            let row = (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                })
                .find(|l| l.starts_with('│'))
                .unwrap();
            (x, row)
        };
        let (_, row) = search_box(&mut app);
        assert!(row.contains("END") && !row.contains("START"), "{row}");

        app.on_key(KeyEvent::from(KeyCode::Home));
        let (x, row) = search_box(&mut app);
        assert!(row.contains("START") && !row.contains("END"), "{row}");
        assert_eq!(x, 1, "right after the border");

        // Typing goes in at the cursor, which stays on screen.
        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        app.on_key(KeyEvent::from(KeyCode::Char('!')));
        assert!(app.input.text().starts_with("START! x"));
        assert_eq!(search_box(&mut app).0, 7);
        app.on_key(KeyEvent::from(KeyCode::End));
        let (x, row) = search_box(&mut app);
        assert!(row.contains("END"), "{row}");
        assert!(x < 39, "cursor at {x}, past the border");
    }

    #[test]
    fn search_box_recalls_earlier_searches() {
        let mut app = app_with_results();
        for query in ["aphex", "autechre"] {
            app.on_key(KeyEvent::from(KeyCode::Char('s')));
            app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
            for c in query.chars() {
                app.on_key(KeyEvent::from(KeyCode::Char(c)));
            }
            app.on_key(KeyEvent::from(KeyCode::Enter));
        }
        app.on_key(KeyEvent::from(KeyCode::Char('s')));
        app.on_key(KeyEvent::from(KeyCode::Up));
        assert_eq!(app.input.text(), "aphex");
        app.on_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(app.input.text(), "autechre");
        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.focus, Focus::List);
    }

    #[test]
    fn cursor_row_stays_visible_while_typing() {
        use ratatui::style::Color;
        let mut app = app_with_results();
        let mut terminal = Terminal::new(TestBackend::new(110, 16)).unwrap();
        let mut cursor_bg = |app: &mut App| {
            terminal.draw(|f| ui::render(f, app)).unwrap();
            let buf = terminal.backend().buffer();
            let y = (0..buf.area.height)
                .find(|&y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                        .contains("▸ Boards")
                })
                .unwrap();
            // The bar must cover the availability cell too.
            (buf[(2, y)].bg, buf[(buf.area.width - 3, y)].bg)
        };
        assert_eq!(cursor_bg(&mut app), (Color::DarkGray, Color::DarkGray));
        app.focus = Focus::Input;
        assert_eq!(cursor_bg(&mut app), (Color::DarkGray, Color::DarkGray));
    }

    #[test]
    fn help_line_keeps_quit_and_tabs_at_80_columns() {
        let mut app = app_with_results();
        for tab in Tab::ORDER {
            app.tab = tab;
            let screen = draw_at(&mut app, 80, 16);
            let help = screen.lines().last().unwrap();
            assert!(help.contains("q quit · 1-8 tabs"), "{tab:?}: {help}");
        }
    }

    #[test]
    fn finished_downloads_have_a_dim_bar() {
        use ratatui::style::Color;
        let mut app = app_with_results();
        app.tab = Tab::Transfers;
        // The selected first row is the active one; its bar colours are
        // overridden by the selection.
        for (id, state) in [
            (
                1,
                DownloadState::Transferring {
                    received: 1,
                    size: 2,
                },
            ),
            (
                2,
                DownloadState::Completed {
                    path: PathBuf::from("/tmp/02.flac"),
                },
            ),
        ] {
            app.on_event(Event::Download {
                id,
                username: "alice".into(),
                filename: format!("a\\0{id}.flac"),
                state,
            });
        }
        let mut terminal = Terminal::new(TestBackend::new(110, 16)).unwrap();
        terminal.draw(|f| ui::render(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let row = |y: u16| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        };
        let y = (0..buf.area.height)
            .find(|&y| row(y).contains("02.flac"))
            .unwrap();
        let x = (0..buf.area.width)
            .find(|&x| buf[(x, y)].symbol() == "━")
            .unwrap();
        assert_eq!(buf[(x, y)].fg, Color::DarkGray, "{}", row(y));
    }

    /// The first row inside the bordered list that starts at column `x`.
    fn first_list_row(app: &mut App, x: usize) -> String {
        let screen = draw(app);
        let line = screen.lines().nth(2).unwrap();
        line.chars().skip(x + 1).take(20).collect()
    }

    #[test]
    fn lists_scroll_only_at_their_edges() {
        let mut app = app_with_results();
        for i in 0..40 {
            app.wishlist.add(&format!("query {i:02}"));
            app.chats.open(&format!("user{i:02}"));
        }
        // Going up from the bottom keeps the view still until the top edge.
        app.on_key(KeyEvent::from(KeyCode::Char('7')));
        app.on_key(KeyEvent::from(KeyCode::Char('G')));
        let top = first_list_row(&mut app, 0);
        app.on_key(KeyEvent::from(KeyCode::Char('k')));
        assert_eq!(first_list_row(&mut app, 0), top, "wishlist");

        app.on_key(KeyEvent::from(KeyCode::Char('5')));
        app.on_key(KeyEvent::from(KeyCode::Char('G')));
        let top = first_list_row(&mut app, 0);
        app.on_key(KeyEvent::from(KeyCode::Char('k')));
        assert_eq!(first_list_row(&mut app, 0), top, "conversations");
    }

    #[test]
    fn renders_transfers() {
        let mut app = app_with_results();
        app.tab = Tab::Transfers;
        app.on_event(Event::Download {
            id: 1,
            username: "alice".into(),
            filename: "a\\01 - Track.flac".into(),
            state: DownloadState::Transferring {
                received: 15_000_000,
                size: 30_000_000,
            },
        });
        app.on_event(Event::Download {
            id: 2,
            username: "bob".into(),
            filename: "a\\02 - Other.flac".into(),
            state: DownloadState::Completed {
                path: PathBuf::from("/tmp/02 - Other.flac"),
            },
        });
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("downloading"));
        assert!(screen.contains("50%"));
        assert!(screen.contains("done"));
        assert!(screen.contains("2 Downloads (1)"));
        assert!(screen.contains("now · peak"), "speed graph shown");

        app.settings.speed_graph = false;
        assert!(!draw(&mut app).contains("now · peak"));
    }

    #[test]
    fn downloads_group_by_user_and_folder() {
        let mut app = app_with_results();
        app.tab = Tab::Transfers;
        let download = |id, username: &str, filename: &str, state| Event::Download {
            id,
            username: username.into(),
            filename: filename.into(),
            state,
        };
        app.on_event(download(
            1,
            "alice",
            "Music\\Artist\\Album\\01 - Track.flac",
            DownloadState::Completed {
                path: PathBuf::from("/tmp/01 - Track.flac"),
            },
        ));
        app.on_event(download(
            2,
            "alice",
            "Music\\Artist\\Album\\02 - Other.flac",
            DownloadState::Queued { place: None },
        ));
        let screen = draw(&mut app);
        println!("{screen}");
        let lines: Vec<&str> = screen.lines().collect();
        let at = |s: &str| lines.iter().position(|l| l.contains(s)).unwrap();
        assert!(lines[at("Artist\\Album")].contains("1/2 done"));
        assert!(lines[at("Artist\\Album")].contains("50%"));
        assert!(at("alice") < at("Artist\\Album"));
        assert!(at("Artist\\Album") < at("01 - Track.flac"));
        assert!(at("01 - Track.flac") < at("02 - Other.flac"));
        assert!(lines[at("alice")].contains("▾ alice"));

        // h on a file closes its folder; the heading sums it up below.
        app.on_key(KeyEvent::from(KeyCode::Char('h')));
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("▸ Artist\\Album"));
        assert!(!screen.contains("02 - Other.flac"));
        assert!(screen.contains("2 files, 1 done"));
        app.on_event(download(
            2,
            "alice",
            "Music\\Artist\\Album\\02 - Other.flac",
            DownloadState::Failed {
                reason: "cancelled".into(),
            },
        ));
        let screen = draw(&mut app);
        println!("{screen}");
        let folder = screen.lines().find(|l| l.contains("▸ Artist\\Album"));
        assert!(folder.unwrap().contains("1 failed"));

        app.on_key(KeyEvent::from(KeyCode::Char('f')));
        assert_eq!(app.status, "downloads in queue order");
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(!screen.contains(" Artist\\Album"));
        assert!(!screen.contains("1/2 done"));
    }

    #[test]
    fn downloads_stay_readable_at_80_columns() {
        let mut app = app_with_results();
        app.tab = Tab::Transfers;
        app.on_event(Event::Download {
            id: 1,
            username: "alice".into(),
            filename: "a\\01 - Ready Lets Go.flac".into(),
            state: DownloadState::Transferring {
                received: 15_000_000,
                size: 30_000_000,
            },
        });
        let screen = draw_at(&mut app, 80, 16);
        println!("{screen}");
        // The list row itself, not the detail pane below it.
        let row = screen.lines().find(|l| l.contains("downloading")).unwrap();
        assert!(row.contains("50%"));
        assert!(row.contains("01 - Ready Lets Go.flac"), "{row}");
    }

    #[test]
    fn renders_login() {
        let mut form = LoginForm::new("alice".into());
        form.on_key(KeyEvent::from(KeyCode::Char('x')));
        form.failed("Wrong password for this username.".into());
        let mut terminal = Terminal::new(TestBackend::new(90, 22)).unwrap();
        terminal
            .draw(|f| login::render(f, &form, "~/.config/crabseek/config.toml"))
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect();
        println!("{screen}");
        assert!(screen.contains(" alice"));
        assert!(screen.contains("Wrong password"));
    }

    #[test]
    fn renders_settings_while_editing() {
        let mut app = app_with_results();
        app.tab = Tab::Settings;
        app.on_key(KeyEvent::from(KeyCode::Char('a')));
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("Download folder"));
        assert!(screen.contains("~/"));
        assert!(screen.contains("Tab complete folder"));
        // Keys go to the path editor, not to tab switching.
        app.on_key(KeyEvent::from(KeyCode::Char('1')));
        assert_eq!(app.tab, Tab::Settings);
    }

    #[test]
    fn restores_saved_downloads() {
        use crate::persist::{SavedDownload, SavedStatus};
        let saved = vec![
            SavedDownload {
                username: "a".into(),
                filename: "x\\1.flac".into(),
                status: SavedStatus::Completed {
                    path: "/m/1.flac".into(),
                },
            },
            SavedDownload {
                username: "a".into(),
                filename: "x\\2.flac".into(),
                status: SavedStatus::Pending,
            },
        ];
        let app = App::new(
            Client::offline(),
            "me".into(),
            &Config::default(),
            saved,
            None,
        )
        .unwrap();
        assert_eq!(app.transfers.list.len(), 2);
        assert!(matches!(
            app.transfers.list[0].state,
            DownloadState::Completed { .. }
        ));
        // The offline client cannot queue, so the pending one is marked failed
        // instead of disappearing.
        assert!(matches!(
            app.transfers.list[1].state,
            DownloadState::Failed { .. }
        ));
        assert!(!app.transfers.dirty);
    }

    #[test]
    fn digits_switch_tabs_and_every_list_moves_alike() {
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Enter)); // expand: 5 rows
        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(app.results.selected_index(), Some(3));
        app.on_key(KeyEvent::from(KeyCode::Char('G')));
        assert_eq!(app.results.selected_index(), Some(4));
        app.on_key(KeyEvent::from(KeyCode::Char('g')));
        assert_eq!(app.results.selected_index(), Some(0));
        app.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(
            app.results.selected_index(),
            Some(4),
            "half a page, clamped"
        );
        app.on_key(KeyEvent::from(KeyCode::Up));
        assert_eq!(app.results.selected_index(), Some(3));

        app.on_key(KeyEvent::from(KeyCode::Char('3')));
        assert_eq!(app.tab, Tab::Uploads);
        app.on_key(KeyEvent::from(KeyCode::Char('4')));
        assert_eq!(app.tab, Tab::Browse);
        app.on_key(KeyEvent::from(KeyCode::F(5)));
        assert_eq!(app.tab, Tab::Chat);
        app.on_key(KeyEvent::from(KeyCode::Char('8')));
        assert_eq!(app.tab, Tab::Settings);
        // Settings has the same motions as the other lists.
        app.on_key(KeyEvent::from(KeyCode::Char('G')));
        assert_eq!(app.settings.selected, app.settings.items().len() - 1);
        app.on_key(KeyEvent::from(KeyCode::Char('g')));
        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(app.settings.selected, 1);
        app.on_key(KeyEvent::from(KeyCode::Char('1')));
        assert_eq!(app.tab, Tab::Search);
        assert_eq!(app.results.selected_index(), Some(3));
    }

    #[test]
    fn enter_on_a_file_downloads_it() {
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Enter)); // open the folder
        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        app.on_key(KeyEvent::from(KeyCode::Enter));
        // The offline client refuses, which shows the download was tried
        // instead of the folder being closed.
        assert_eq!(app.status, "client has shut down");
        assert_eq!(app.results.selected_index(), Some(2));
    }

    #[test]
    fn x_removes_the_row_and_shift_x_clears_finished() {
        let mut app = app_with_results();
        let download = |id, state| Event::Download {
            id,
            username: "alice".into(),
            filename: format!("Music\\{id}.flac"),
            state,
        };
        let done = || DownloadState::Completed {
            path: "/dl/x.flac".into(),
        };
        let failed = || DownloadState::Failed {
            reason: "cancelled".into(),
        };
        app.on_event(download(1, done()));
        app.on_event(download(
            2,
            DownloadState::Transferring {
                received: 10,
                size: 100,
            },
        ));
        app.on_event(download(3, failed()));
        app.on_key(KeyEvent::from(KeyCode::Char('2')));
        let ids = |app: &App| app.transfers.list.iter().map(|t| t.id).collect::<Vec<_>>();

        app.on_key(KeyEvent::from(KeyCode::Char('x')));
        assert_eq!(ids(&app), [2, 3]);
        assert_eq!(app.status, "removed 1.flac");
        // A running one is cancelled and removed; its cancel arrives later
        // and must not bring the row back.
        app.on_key(KeyEvent::from(KeyCode::Char('x')));
        app.on_event(download(2, failed()));
        assert_eq!(ids(&app), [3]);

        app.on_event(download(4, done()));
        app.on_event(download(5, DownloadState::Queued { place: Some(1) }));
        app.on_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT));
        assert_eq!(ids(&app), [5]);
        assert_eq!(app.status, "cleared 2 finished downloads");
    }

    #[test]
    fn browse_from_search_result() {
        use crabseek_proto::shares::{SharedDirectory, SharedFileList};
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Char('b')));
        assert_eq!(app.tab, Tab::Browse);
        assert_eq!(app.browse.as_ref().unwrap().username, "alice");
        assert!(draw(&mut app).contains("asking alice for their share list"));

        let dir = |path: &str, name: &str| SharedDirectory {
            path: path.into(),
            files: vec![SearchFile {
                filename: name.into(),
                size: 1_000_000,
                extension: "flac".into(),
                attributes: vec![(1, 60), (4, 44100), (5, 16)],
            }],
        };
        app.on_event(Event::BrowseResult {
            username: "alice".into(),
            list: SharedFileList {
                dirs: vec![
                    dir("Music\\Aphex Twin\\SAW 85-92", "01 - Xtal.flac"),
                    dir(
                        "Music\\Boards of Canada\\Geogaddi",
                        "01 - Ready Lets Go.flac",
                    ),
                ],
                private_dirs: vec![],
            },
        });
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("alice: 2 folders, 2 files"));
        assert!(screen.contains("Aphex Twin\\SAW 85-92"));
        // Downloading from the browse tree uses the full remote path.
        app.on_key(KeyEvent::from(KeyCode::Enter));
        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(
            app.browse_results.selection_files(),
            [(
                "alice".to_owned(),
                "Music\\Aphex Twin\\SAW 85-92\\01 - Xtal.flac".to_owned()
            )]
        );
    }

    #[test]
    fn buddies_tab() {
        use crabseek_proto::server::{OnlineStatus, ServerResponse, UserStats, WatchedUser};

        let mut app = app_with_results();
        // `A` on a search result adds its user.
        app.on_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
        assert_eq!(app.status, "added alice to buddies");
        app.on_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
        assert_eq!(app.status, "alice is already a buddy");

        // `a` on the Buddies tab asks for a name; digits are typed, not counts.
        app.on_key(KeyEvent::from(KeyCode::F(6)));
        assert_eq!(app.tab, Tab::Buddies);
        app.on_key(KeyEvent::from(KeyCode::Char('a')));
        for c in "bob2".chars() {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        assert!(draw(&mut app).contains("Add buddy"));
        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.status, "added bob2 to buddies");
        assert_eq!(app.tab, Tab::Buddies);

        app.on_event(Event::ServerMessage(ServerResponse::WatchUser {
            username: "alice".into(),
            user: Some(WatchedUser {
                status: OnlineStatus::Online,
                stats: UserStats {
                    avg_speed: 1_500_000,
                    upload_num: 0,
                    files: 12_345,
                    dirs: 830,
                },
                country: Some("HU".into()),
            }),
        }));
        app.on_event(Event::ServerMessage(ServerResponse::WatchUser {
            username: "bob2".into(),
            user: None,
        }));
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("Buddies (1/2 online)"));
        assert!(screen.contains("6 Buddies (1)"));
        assert!(screen.contains("●  online        alice"));
        assert!(screen.contains("12345 files · 830 dirs"));
        assert!(screen.contains("HU"));
        assert!(screen.contains("✗  no such user  bob2"));

        app.on_event(Event::ServerMessage(ServerResponse::UserStatus {
            username: "alice".into(),
            status: OnlineStatus::Away,
            privileged: false,
        }));
        assert!(draw(&mut app).contains("◐  away"));

        // The cursor is on alice (first row); `x` removes her.
        app.on_key(KeyEvent::from(KeyCode::Char('x')));
        assert_eq!(app.status, "removed alice from buddies");
        assert_eq!(app.buddies.names(), ["bob2"]);
    }

    #[test]
    fn search_box_keys() {
        let alt_s = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT);
        let mut app = App::new(
            Client::offline(),
            "me".into(),
            &Config::default(),
            vec![],
            None,
        )
        .unwrap();
        // Starts in the list, so keys are commands, not text.
        assert_eq!((app.tab, app.focus), (Tab::Search, Focus::List));
        assert!(draw(&mut app).contains("press s or / to search"));
        app.on_key(KeyEvent::from(KeyCode::Char('s')));
        assert_eq!(app.focus, Focus::Input);
        // Inside the box `s` is just a letter; Alt-s goes back.
        app.on_key(KeyEvent::from(KeyCode::Char('s')));
        assert_eq!(app.input.text(), "s");
        app.on_key(alt_s);
        assert_eq!(app.focus, Focus::List);
        assert_eq!(app.input.text(), "s");

        // Alt-s and `/` open the search from other tabs, even from a
        // text box there.
        app.on_key(KeyEvent::from(KeyCode::F(6)));
        app.on_key(KeyEvent::from(KeyCode::Char('a')));
        app.on_key(alt_s);
        assert_eq!((app.tab, app.focus), (Tab::Search, Focus::Input));
        app.on_key(KeyEvent::from(KeyCode::Esc));
        app.on_key(KeyEvent::from(KeyCode::F(2)));
        app.on_key(KeyEvent::from(KeyCode::Char('/')));
        assert_eq!((app.tab, app.focus), (Tab::Search, Focus::Input));

        app.on_key(KeyEvent::from(KeyCode::Esc));
        app.on_key(KeyEvent::from(KeyCode::Char('q')));
        assert!(app.quit);
    }

    #[test]
    fn format_filter_survives_new_browse_and_search() {
        use super::results::FormatFilter;
        use crabseek_proto::shares::{SharedDirectory, SharedFileList};

        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Char('f')));
        assert_eq!(app.results.filter(), FormatFilter::Flac);
        // A new search keeps the format.
        app.on_key(KeyEvent::from(KeyCode::Char('s')));
        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.results.filter(), FormatFilter::Flac);

        let share = |files: &[&str]| SharedFileList {
            dirs: vec![SharedDirectory {
                path: "Music\\Album".into(),
                files: files
                    .iter()
                    .map(|name| SearchFile {
                        filename: (*name).into(),
                        size: 1_000_000,
                        extension: String::new(),
                        attributes: vec![],
                    })
                    .collect(),
            }],
            private_dirs: vec![],
        };
        app.tab = Tab::Browse;
        // Browse starts on its list; `b` opens the username box.
        app.on_key(KeyEvent::from(KeyCode::Char('b')));
        app.browse_input.set("alice");
        app.on_key(KeyEvent::from(KeyCode::Enter));
        app.on_event(Event::BrowseResult {
            username: "alice".into(),
            list: share(&["1.flac", "2.mp3", "cover.jpg"]),
        });
        app.on_key(KeyEvent::from(KeyCode::Char('f')));
        let screen = draw(&mut app);
        println!("{screen}");
        // Totals, then what the filter lets through: the FLAC and the cover.
        assert!(screen.contains("alice: 1 folders, 3 files · [FLAC] 1 folders, 2 files"));

        // Browsing someone else keeps FLAC on.
        app.on_key(KeyEvent::from(KeyCode::Char('b')));
        app.browse_input.set("bob");
        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert!(draw(&mut app).contains("bob · [FLAC]"));
        app.on_event(Event::BrowseResult {
            username: "bob".into(),
            list: share(&["1.mp3"]),
        });
        assert_eq!(app.browse_results.filter(), FormatFilter::Flac);
        assert!(draw(&mut app).contains("nothing in this format"));
    }

    #[test]
    fn wishlist_from_search_and_tab() {
        let mut app = app_with_results();
        // `w` on the results keeps the search on the wishlist.
        app.on_key(KeyEvent::from(KeyCode::Char('w')));
        assert_eq!(app.status, "added \"boards of canada\" to the wishlist");
        app.on_key(KeyEvent::from(KeyCode::Char('w')));
        assert!(app.status.contains("already on the wishlist"));

        app.on_key(KeyEvent::from(KeyCode::Char('7')));
        assert_eq!(app.tab, Tab::Wishlist);
        app.on_key(KeyEvent::from(KeyCode::Char('a')));
        for c in "aphex twin".chars() {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.wishlist.queries(), ["boards of canada", "aphex twin"]);

        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("7 Wishlist"));
        assert!(screen.contains("aphex twin"));
        assert!(screen.contains("not run yet"));

        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        app.on_key(KeyEvent::from(KeyCode::Char('x')));
        assert_eq!(app.wishlist.queries(), ["boards of canada"]);
    }

    #[test]
    fn help_window_scrolls_on_a_short_terminal() {
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Char('?')));
        let last = "confirm / leave the box";
        let screen = draw(&mut app);
        assert!(screen.contains("Help – Search"));
        assert!(screen.contains("PgUp/PgDn scroll"));
        assert!(!screen.contains(last));
        app.on_key(KeyEvent::from(KeyCode::Char('G')));
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains(last), "the end of the help is reachable");
        // Clamped at the end, so one k scrolls back at once.
        let end = app.help_scroll;
        app.on_key(KeyEvent::from(KeyCode::Char('k')));
        assert_eq!(app.help_scroll, end - 1);
        // Reopening starts from the top.
        app.on_key(KeyEvent::from(KeyCode::Esc));
        app.on_key(KeyEvent::from(KeyCode::Char('?')));
        assert!(draw(&mut app).contains("Help – Search"));
        assert_eq!(app.help_scroll, 0);
    }

    #[test]
    fn help_window_and_list_focus_on_start() {
        let mut app = App::new(
            Client::offline(),
            "me".into(),
            &Config::default(),
            vec![],
            None,
        )
        .unwrap();
        // Both Search and Browse start on their lists, not in a text box.
        assert_eq!(app.focus, Focus::List);
        app.on_key(KeyEvent::from(KeyCode::Char('4')));
        assert_eq!(app.tab, Tab::Browse);
        assert_eq!(app.browse_focus, Focus::List);
        // So `?` opens the help instead of being typed.
        app.on_key(KeyEvent::from(KeyCode::Char('?')));
        assert!(app.help);
        let screen = draw(&mut app);
        assert!(screen.contains("Help – Browse"));
        // Keys are swallowed while it is open; Esc closes it.
        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        assert!(app.help);
        app.on_key(KeyEvent::from(KeyCode::Esc));
        assert!(!app.help);

        app.on_key(KeyEvent::from(KeyCode::Char('7')));
        app.on_key(KeyEvent::from(KeyCode::Char('?')));
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("Help – Wishlist"));
        assert!(screen.contains("12 minutes"));
        // `q` closes the help rather than quitting.
        app.on_key(KeyEvent::from(KeyCode::Char('q')));
        assert!(!app.help && !app.quit);
    }

    #[test]
    fn chat_receives_opens_and_renders() {
        let mut app = app_with_results();
        app.on_event(Event::PrivateMessage {
            timestamp: chat::now(),
            username: "carol".into(),
            message: "szia! megvan még a Geogaddi FLAC-ben?".into(),
            new: true,
        });
        assert_eq!(app.chats.total_unread(), 1);
        assert!(app.status.starts_with("message from carol"));
        assert!(draw(&mut app).contains("5 Chat (1)"));

        // `m` on a search result writes to that row's user.
        app.on_key(KeyEvent::from(KeyCode::Char('m')));
        assert_eq!(app.tab, Tab::Chat);
        assert_eq!(app.chats.selected().unwrap().username, "alice");
        assert!(app.chats.input.is_some());
        for c in "hello".chars() {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        app.on_key(KeyEvent::from(KeyCode::Esc));

        // Reading carol's conversation clears its unread count.
        app.on_key(KeyEvent::from(KeyCode::Char('5')));
        app.on_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(app.chats.selected().unwrap().username, "carol");
        assert_eq!(app.chats.total_unread(), 0);
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("carol: szia! megvan"));
        assert!(screen.contains("Conversations"));

        // Sending with an offline client reports the error and keeps the
        // conversation unchanged.
        app.on_key(KeyEvent::from(KeyCode::Char('i')));
        for c in "igen".chars() {
            app.on_key(KeyEvent::from(KeyCode::Char(c)));
        }
        app.on_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.status, "client has shut down");
        assert_eq!(app.chats.selected().unwrap().messages.len(), 1);
    }

    #[test]
    fn chat_scrolls_back_to_the_oldest_message() {
        let mut app = app_with_results();
        for i in 0..100 {
            app.on_event(Event::PrivateMessage {
                timestamp: chat::now(),
                username: "carol".into(),
                message: format!("message {i}"),
                new: true,
            });
        }
        app.on_key(KeyEvent::from(KeyCode::F(5)));
        assert_eq!(app.tab, Tab::Chat);
        // It would repeat the newest message.
        app.status.clear();
        let screen = draw(&mut app);
        assert!(screen.contains("carol: message 99"));
        assert!(!screen.contains("carol: message 0 "));
        // Far more pages than needed: the scroll stops at the oldest.
        for _ in 0..50 {
            app.on_key(KeyEvent::from(KeyCode::PageUp));
            draw(&mut app);
        }
        let screen = draw(&mut app);
        println!("{screen}");
        assert!(screen.contains("carol: message 0"));
        assert!(!screen.contains("carol: message 99"));
        assert!(screen.contains("lines up"));
        // Writing works from the scrolled view, and PageDown goes back.
        app.on_key(KeyEvent::from(KeyCode::Char('i')));
        for _ in 0..50 {
            app.on_key(KeyEvent::from(KeyCode::PageDown));
        }
        let screen = draw(&mut app);
        assert!(screen.contains("carol: message 99"));
        assert!(!screen.contains("lines up"));
    }

    #[test]
    fn download_key_on_offline_client_reports_error() {
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Char('d')));
        assert_eq!(app.status, "client has shut down");
    }

    #[test]
    fn errors_show_bold_in_the_status_line() {
        use ratatui::style::Modifier;
        let status_bold = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(110, 16)).unwrap();
            terminal.draw(|f| ui::render(f, app)).unwrap();
            // The status line sits above the help line.
            let buf = terminal.backend().buffer();
            buf[(0, buf.area.height - 2)]
                .modifier
                .contains(Modifier::BOLD)
        };
        let mut app = app_with_results();
        app.on_key(KeyEvent::from(KeyCode::Char('d')));
        assert!(status_bold(&mut app));
        // Any later status is a normal one again.
        app.on_key(KeyEvent::from(KeyCode::Char('w')));
        assert!(app.status.contains("wishlist"), "{}", app.status);
        assert!(!status_bold(&mut app));
    }

    /// Alt with a digit does nothing: the digits switch tabs on their own.
    #[test]
    fn alt_digits_do_not_switch_tabs() {
        let mut app = App::new(
            Client::offline(),
            "me".into(),
            &Config::default(),
            vec![],
            None,
        )
        .unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::ALT));
        assert_eq!(app.tab, Tab::Search);
        app.on_key(KeyEvent::from(KeyCode::Char('4')));
        assert_eq!(app.tab, Tab::Browse);
    }

    #[test]
    fn browse_hint_names_the_key_that_opens_the_box() {
        let mut app = App::new(
            Client::offline(),
            "me".into(),
            &Config::default(),
            vec![],
            None,
        )
        .unwrap();
        app.on_key(KeyEvent::from(KeyCode::Char('4')));
        assert!(draw(&mut app).contains("Press b to type a username"));
        app.on_key(KeyEvent::from(KeyCode::Char('b')));
        assert_eq!(app.browse_focus, Focus::Input);
    }

    #[test]
    fn failed_saves_are_retried() {
        let dir = std::env::temp_dir().join(format!("crabseek-persist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A file where the save folder should be makes every save fail.
        let blocked = dir.join("blocked");
        std::fs::write(&blocked, "").unwrap();
        let (downloads, chats) = (blocked.join("downloads.json"), blocked.join("chats.json"));
        let mut app = App::new(
            Client::offline(),
            "me".into(),
            &Config::default(),
            vec![],
            Some(downloads.clone()),
        )
        .unwrap()
        .with_chats(vec![], Some(chats.clone()));
        app.chats.dirty = true;
        app.transfers.dirty = true;

        app.persist();
        assert!(app.chats.dirty && app.transfers.dirty);
        assert!(app.status_error.is_some());

        std::fs::remove_file(&blocked).unwrap();
        app.persist();
        assert!(!app.chats.dirty && !app.transfers.dirty);
        assert!(downloads.exists() && chats.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
