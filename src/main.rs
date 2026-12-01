mod config;
mod daily;
mod db;
mod error;
mod resources;

use config::Config;
use daily::Kind;
use resources::artwork::{self, Artwork};
use resources::definition::{self, Definition};
use resources::quote::{self, Quote};
use resources::scripture::{self, Scripture};

use std::convert::Infallible;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use askama::Template;
use axum::{
    Form, Router,
    body::Body,
    extract::{self, Query, Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    response::sse::{Event, KeepAlive, Sse},
    routing::{get, post},
};
use sqlx::SqlitePool;
use tokio::sync::broadcast;
use tokio_stream::{Stream, StreamExt, wrappers::BroadcastStream};
use tower::ServiceExt;
use tower_http::services::ServeFile;

#[derive(Clone)]
struct AppState {
    pool:       SqlitePool,
    images_dir: Arc<Path>,
    /// Kinds whose daily pick may have changed, for `/api/events`.
    changes:    broadcast::Sender<Kind>,
}

/// Any failure inside a handler: logged, and reported to the browser as a 500.
struct AppError(error::Error);

impl<E: Into<error::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        eprintln!("error: {}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
    }
}

type HandlerResult<T> = std::result::Result<T, AppError>;

#[derive(Template)]
#[template(path = "admin.html")]
struct AdminTemplate {
    quote_count:          usize,
    quotes:               Vec<Quote>,
    authors:              Vec<String>,
    works:                Vec<String>,
    quotes_json:          String,
    artwork_count:        usize,
    artworks:             Vec<Artwork>,
    artists:              Vec<String>,
    definition_count:     usize,
    definitions_en:       Vec<Definition>,
    definitions_fr:       Vec<Definition>,
    scripture_count:      usize,
    scriptures:           Vec<Scripture>,
    error:                Option<String>,
}

#[derive(serde::Deserialize, Default)]
struct AdminQuery {
    error: Option<String>,
}

/// All four display pages in one document; the quote is shown first.
#[derive(Template)]
#[template(path = "display.html")]
struct DisplayTemplate {
    quote:     Option<Quote>,
    artwork:   Option<Artwork>,
    word_en:   Option<Definition>,
    word_fr:   Option<Definition>,
    scripture: Option<Scripture>,
}

#[derive(serde::Deserialize)]
struct DeleteForm {
    id: i64,
}

#[derive(serde::Deserialize)]
struct NewQuoteForm {
    text:     String,
    author:   String,
    work:     String,
    date:     String,
    language: String,
}

#[derive(serde::Deserialize)]
struct EditQuoteForm {
    id:       i64,
    text:     String,
    author:   String,
    work:     String,
    date:     String,
    language: String,
}

#[derive(serde::Deserialize)]
struct NewArtworkForm {
    url:    String,
    artist: String,
    work:   String,
    date:   String,
}

#[derive(serde::Deserialize)]
struct LinkForm {
    link: String,
}

#[derive(serde::Deserialize)]
struct NewDefinitionForm {
    word_fr: String,
    word_en: String,
}

#[derive(serde::Deserialize)]
struct EditDefinitionForm {
    id:          i64,
    word:        String,
    translation: String,
    definition:  String,
}

#[derive(serde::Deserialize)]
struct NewScriptureForm {
    book:        String,
    chapter:     u16,
    verse_start: u16,
    #[serde(default, deserialize_with = "empty_as_none")]
    verse_end:   Option<u16>,
    text:        String,
}

/// An optional number input left blank is submitted as an empty string,
/// which would otherwise fail to parse and reject the whole form.
fn empty_as_none<'de, D, T>(de: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let s: Option<String> = serde::Deserialize::deserialize(de)?;
    match s.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(s)         => s.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

#[tokio::main]
async fn main() {
    let config = Config::from_env();
    let pool = db::connect(&config).await.unwrap_or_else(|e| {
        eprintln!("failed to open database {}: {e}", config.database_path().display());
        std::process::exit(1);
    });

    // Scriptures saved as one line get their verse breaks back, in the background.
    tokio::spawn({
        let pool = pool.clone();
        async move {
            if let Err(e) = scripture::restore_verse_breaks(&pool).await {
                eprintln!("restoring verse breaks: {e}");
            }
        }
    });

    let (changes, _) = broadcast::channel(16);
    let state = AppState { pool, images_dir: config.images_dir().into(), changes };
    println!("Server listening on http://{}", config.bind);

    let app = Router::new()
        .route("/",                          get(display))
        .route("/api/wotd",                  get(api_wotd))
        .route("/api/quote",                 get(api_quote))
        .route("/api/artwork",               get(api_artwork))
        .route("/api/events",                get(api_events))
        .route("/reroll/{page}",             post(reroll))
        .route("/favicon.svg",               get(favicon))
        .route("/images/{id}/{name}",        get(image))
        .route("/thumbs/{id}",               get(thumb))
        .route("/admin",                     get(admin_get))
        .route("/admin/quotes",              post(admin_quotes_post))
        .route("/admin/quotes/edit",         post(admin_quotes_edit))
        .route("/admin/quotes/delete",       post(admin_quotes_delete))
        .route("/admin/artworks",            post(admin_artworks_post))
        .route("/admin/artworks/link",       post(admin_artworks_link))
        .route("/admin/artworks/delete",     post(admin_artworks_delete))
        .route("/admin/definitions",         post(admin_definitions_post))
        .route("/admin/definitions/edit",    post(admin_definitions_edit))
        .route("/admin/definitions/delete",  post(admin_definitions_delete))
        .route("/admin/scriptures",          post(admin_scriptures_post))
        .route("/admin/scriptures/link",     post(admin_scriptures_link))
        .route("/admin/scriptures/delete",   post(admin_scriptures_delete))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&config.bind).await.unwrap_or_else(|e| {
        eprintln!("failed to bind {}: {e}", config.bind);
        std::process::exit(1);
    });
    let _ = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await;
}

/// Resolves on Ctrl+C or SIGTERM, which `docker stop` sends on every redeploy.
/// Without it the server ignores SIGTERM and is killed after a timeout.
async fn shutdown_signal() {
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => { sigterm.recv().await; }
            Err(_)          => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate => {}
    }
}

// ── Display handlers ──────────────────────────────────────────────────────────

/// The display page; the arrow keys switch between its four parts in place.
async fn display(State(state): State<AppState>) -> HandlerResult<Html<String>> {
    Ok(Html(DisplayTemplate {
        quote:     daily::todays(&state.pool, Kind::Quote).await?,
        artwork:   daily::todays(&state.pool, Kind::Artwork).await?,
        word_en:   daily::todays(&state.pool, Kind::WordEn).await?,
        word_fr:   daily::todays(&state.pool, Kind::WordFr).await?,
        scripture: daily::todays(&state.pool, Kind::Scripture).await?,
    }.render()?))
}

/// Today's two words as JSON, for the Android live wallpaper.
/// `next_rollover` says when they change, barring a manual reroll.
async fn api_wotd(State(state): State<AppState>) -> HandlerResult<Response> {
    let word = |d: Option<Definition>| {
        d.map(|d| serde_json::json!({
            "word":        d.word,
            "translation": d.translation,
            "definition":  d.definition,
        }))
    };
    let body = serde_json::json!({
        "day":           daily::today().to_string(),
        "next_rollover": daily::next_rollover().to_rfc3339(),
        "french":        word(daily::todays(&state.pool, Kind::WordFr).await?),
        "english":       word(daily::todays(&state.pool, Kind::WordEn).await?),
    });
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(body)).into_response())
}

/// Today's quote as JSON, for the macOS wallpaper agent.
/// `next_rollover` says when it changes, barring a manual reroll.
async fn api_quote(State(state): State<AppState>) -> HandlerResult<Response> {
    let quote = daily::todays::<Quote>(&state.pool, Kind::Quote).await?;
    let body = serde_json::json!({
        "day":           daily::today().to_string(),
        "next_rollover": daily::next_rollover().to_rfc3339(),
        "quote":         quote.map(|q| serde_json::json!({
            "text":   q.text,
            "author": q.author,
            "work":   q.work,
        })),
    });
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(body)).into_response())
}

/// Today's artwork as JSON, for the macOS wallpaper agent. `image_url` is
/// relative to the server. `next_rollover` says when it changes, barring a
/// manual reroll.
async fn api_artwork(State(state): State<AppState>) -> HandlerResult<Response> {
    let artwork = daily::todays::<Artwork>(&state.pool, Kind::Artwork).await?;
    let body = serde_json::json!({
        "day":           daily::today().to_string(),
        "next_rollover": daily::next_rollover().to_rfc3339(),
        "artwork":       artwork.map(|a| serde_json::json!({
            "id":        a.id,
            "image_url": a.image_url(),
            "artist":    a.artist,
            "work":      a.work,
            "date":      a.date,
        })),
    });
    Ok(([(header::CACHE_CONTROL, "no-store")], axum::Json(body)).into_response())
}

/// A server-sent event, whose data is a kind (`quote`, `word_en`, …), each
/// time that kind's pick for today may have changed outside the daily
/// rollover: a reroll, or a quote or artwork added or deleted. Clients refetch it.
/// The rollover itself sends nothing: the first request after it makes the
/// new pick, so clients refetch at `next_rollover` from the JSON endpoints.
async fn api_events(State(state): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    // A lagging receiver has missed changes from long ago; skipping them is fine.
    let events = BroadcastStream::new(state.changes.subscribe())
        .filter_map(|kind| kind.ok())
        .map(|kind| Ok(Event::default().data(kind.as_str())));
    // Comments every 20 s keep proxies and the client from dropping an idle stream.
    Sse::new(events).keep_alive(KeepAlive::new().interval(Duration::from_secs(20)))
}

/// Replace today's pick(s) shown on a display page; its "r" key calls this.
async fn reroll(
    State(state): State<AppState>,
    extract::Path(page): extract::Path<String>,
) -> HandlerResult<StatusCode> {
    let kinds: &[Kind] = match page.as_str() {
        "quote"     => &[Kind::Quote],
        "artwork"   => &[Kind::Artwork],
        "words"     => &[Kind::WordEn, Kind::WordFr],
        "scripture" => &[Kind::Scripture],
        _           => return Ok(StatusCode::NOT_FOUND),
    };
    for &kind in kinds {
        daily::reroll(&state.pool, kind).await?;
        // No subscribers is not an error.
        let _ = state.changes.send(kind);
    }
    Ok(StatusCode::NO_CONTENT)
}

// ── Images ────────────────────────────────────────────────────────────────────

/// A gilded fleur-de-lis, compiled into the binary.
async fn favicon() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, "public, max-age=86400")],
        include_str!("../static/favicon.svg"),
    )
}

/// Full-size artwork image. `name` is only there so browsers save the file
/// under the artwork's name; Content-Disposition says the same for those
/// that look at it.
async fn image(
    State(state): State<AppState>,
    extract::Path((id, _name)): extract::Path<(i64, String)>,
    req: Request,
) -> HandlerResult<Response> {
    let Some(a) = resources::get::<Artwork>(&state.pool, id).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let mut res = serve_file(&a.image_path(&state.images_dir), req).await;
    if res.status().is_success() {
        let name = a.download_name();
        let ascii: String = name.chars().map(|c| if c.is_ascii() { c } else { '_' }).collect();
        let disposition = format!(
            "inline; filename=\"{ascii}\"; filename*=UTF-8''{}",
            urlencoding::encode(&name),
        );
        if let Ok(value) = HeaderValue::from_str(&disposition) {
            res.headers_mut().insert(header::CONTENT_DISPOSITION, value);
        }
    }
    Ok(res)
}

async fn thumb(
    State(state): State<AppState>,
    extract::Path(id): extract::Path<i64>,
    req: Request,
) -> HandlerResult<Response> {
    let Some(a) = resources::get::<Artwork>(&state.pool, id).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    Ok(serve_file(&a.thumb_path(&state.images_dir), req).await)
}

/// Serve `path` (with range and conditional request support). Successful
/// responses are cached forever: an artwork id never gets a different image.
async fn serve_file(path: &Path, req: Request) -> Response {
    let Ok(res) = ServeFile::new(path).oneshot(req).await;
    let mut res = res.map(Body::new);
    if res.status().is_success() {
        res.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    }
    res
}

// ── Admin handlers ────────────────────────────────────────────────────────────

fn err_redirect(tab: &str, e: impl std::fmt::Display) -> Redirect {
    Redirect::to(&format!(
        "/admin?error={}#{}",
        urlencoding::encode(&e.to_string()),
        tab,
    ))
}

async fn admin_get(
    State(state): State<AppState>,
    Query(query): Query<AdminQuery>,
) -> HandlerResult<Html<String>> {
    let quotes         = quote::all(&state.pool).await?;
    let artworks       = artwork::all(&state.pool).await?;
    let definitions_en = definition::all(&state.pool, "english").await?;
    let definitions_fr = definition::all(&state.pool, "french").await?;
    let scriptures     = scripture::all(&state.pool).await?;
    let authors        = quote::unique_authors(&quotes);
    let works          = quote::unique_works(&quotes);
    let artists        = artwork::unique_artists(&artworks);
    let quotes_json    = serde_json::to_string(&quotes).unwrap_or_default();
    let definition_count     = definitions_en.len() + definitions_fr.len();
    let quote_count          = quotes.len();
    let artwork_count        = artworks.len();
    let scripture_count      = scriptures.len();

    let tmpl = AdminTemplate {
        quote_count,
        quotes,
        authors,
        works,
        quotes_json,
        artwork_count,
        artworks,
        artists,
        definition_count,
        definitions_en,
        definitions_fr,
        scripture_count,
        scriptures,
        error: query.error,
    };
    Ok(Html(tmpl.render()?))
}

async fn admin_quotes_post(State(state): State<AppState>, Form(form): Form<NewQuoteForm>) -> Redirect {
    let work = (!form.work.trim().is_empty()).then(|| form.work.trim().to_string());
    let date = (!form.date.trim().is_empty()).then(|| form.date.trim().to_string());
    match quote::add(&state.pool, &Quote {
        id:       0,
        text:     form.text.trim().to_string(),
        author:   form.author.trim().to_string(),
        work,
        date,
        language: form.language,
    }).await {
        Ok(())  => {
            // The first quote added becomes today's.
            let _ = state.changes.send(Kind::Quote);
            Redirect::to("/admin#quotes")
        }
        Err(e)  => err_redirect("quotes", e),
    }
}

async fn admin_quotes_edit(State(state): State<AppState>, Form(form): Form<EditQuoteForm>) -> Redirect {
    // Browsers submit textarea line breaks as CRLF.
    let text = form.text.replace("\r\n", "\n").trim().to_string();
    let author = form.author.trim().to_string();
    if text.is_empty() || author.is_empty() {
        return err_redirect("quotes", "a quote needs its text and its author");
    }
    let work = (!form.work.trim().is_empty()).then(|| form.work.trim().to_string());
    // A date belongs to the work: none without one.
    let date = work.as_ref().and(Some(form.date.trim())).filter(|d| !d.is_empty()).map(str::to_string);
    let result = quote::update(&state.pool, &Quote {
        id:       form.id,
        text,
        author,
        work,
        date,
        language: form.language,
    }).await;
    match result {
        Ok(true) => {
            // If it is today's quote, the display and wallpaper show the new text.
            let _ = state.changes.send(Kind::Quote);
            Redirect::to(&format!("/admin?edited={}#quotes", form.id))
        }
        Ok(false) => err_redirect("quotes", "that quote no longer exists"),
        Err(e)    => err_redirect("quotes", e),
    }
}

async fn admin_quotes_delete(State(state): State<AppState>, Form(form): Form<DeleteForm>) -> HandlerResult<Redirect> {
    quote::delete(&state.pool, form.id).await?;
    // Deleting today's quote makes the next request pick another.
    let _ = state.changes.send(Kind::Quote);
    Ok(Redirect::to("/admin#quotes"))
}

async fn admin_artworks_post(State(state): State<AppState>, Form(form): Form<NewArtworkForm>) -> Redirect {
    let new = artwork::NewArtwork {
        url:    form.url.trim(),
        artist: form.artist.trim(),
        work:   form.work.trim(),
        date:   form.date.trim(),
    };
    match artwork::download_and_add(&state.pool, &state.images_dir, &new).await {
        Ok(())  => {
            // The first artwork added becomes today's.
            let _ = state.changes.send(Kind::Artwork);
            Redirect::to("/admin#artworks")
        }
        Err(e)  => err_redirect("artworks", e),
    }
}

/// One step: look up the Wikipedia/Wikidata link, download the image, store it.
async fn admin_artworks_link(State(state): State<AppState>, Form(form): Form<LinkForm>) -> Redirect {
    match artwork::add_from_link(&state.pool, &state.images_dir, &form.link).await {
        Ok(())  => {
            let _ = state.changes.send(Kind::Artwork);
            Redirect::to("/admin#artworks")
        }
        Err(e)  => err_redirect("artworks", e),
    }
}

async fn admin_artworks_delete(State(state): State<AppState>, Form(form): Form<DeleteForm>) -> HandlerResult<Redirect> {
    artwork::delete(&state.pool, &state.images_dir, form.id).await?;
    // Deleting today's artwork makes the next request pick another.
    let _ = state.changes.send(Kind::Artwork);
    Ok(Redirect::to("/admin#artworks"))
}

async fn admin_definitions_post(State(state): State<AppState>, Form(form): Form<NewDefinitionForm>) -> Redirect {
    let fr = form.word_fr.trim().to_string();
    let en = form.word_en.trim().to_string();
    let mut errors: Vec<String> = Vec::new();
    let fr_fut = async {
        if !fr.is_empty() {
            if let Err(e) = definition::fetch_and_add(&state.pool, &fr, "french").await {
                Some(format!("fr: {e}"))
            } else { None }
        } else { None }
    };
    let en_fut = async {
        if !en.is_empty() {
            if let Err(e) = definition::fetch_and_add(&state.pool, &en, "english").await {
                Some(format!("en: {e}"))
            } else { None }
        } else { None }
    };
    let (fr_err, en_err) = tokio::join!(fr_fut, en_fut);
    let fr_added = !fr.is_empty() && fr_err.is_none();
    let en_added = !en.is_empty() && en_err.is_none();
    errors.extend(fr_err);
    errors.extend(en_err);
    if errors.is_empty() {
        let mut langs: Vec<&str> = Vec::new();
        if fr_added { langs.push("french"); }
        if en_added { langs.push("english"); }
        if langs.is_empty() {
            Redirect::to("/admin#definitions")
        } else {
            Redirect::to(&format!("/admin?added={}#definitions", langs.join(",")))
        }
    } else {
        err_redirect("definitions", errors.join("; "))
    }
}

async fn admin_definitions_edit(State(state): State<AppState>, Form(form): Form<EditDefinitionForm>) -> Redirect {
    let word = form.word.trim();
    if word.is_empty() {
        return err_redirect("definitions", "the word can't be empty");
    }
    // Browsers submit textarea line breaks as CRLF; definitions are stored with LF.
    let definition = form.definition.replace("\r\n", "\n");
    let result = definition::update(&state.pool, &Definition {
        id:          form.id,
        word:        word.to_string(),
        translation: form.translation.trim().to_string(),
        definition:  definition.trim().to_string(),
    }).await;
    match result {
        Ok(Some(lang)) => {
            // If it is one of today's words, the display and wallpapers show the new text.
            let _ = state.changes.send(if lang == "french" { Kind::WordFr } else { Kind::WordEn });
            Redirect::to(&format!("/admin?edited={}#definitions", form.id))
        }
        Ok(None) => err_redirect("definitions", "that word no longer exists"),
        Err(e)   => err_redirect("definitions", e),
    }
}

async fn admin_definitions_delete(State(state): State<AppState>, Form(form): Form<DeleteForm>) -> HandlerResult<Redirect> {
    definition::delete(&state.pool, form.id).await?;
    Ok(Redirect::to("/admin#definitions"))
}

/// One step: parse the BibleGateway link, fetch the KJV text, store it.
async fn admin_scriptures_link(State(state): State<AppState>, Form(form): Form<LinkForm>) -> Redirect {
    let result = async {
        let s = scripture::from_link(&form.link).await?;
        scripture::add(&state.pool, &s).await
    }.await;
    match result {
        Ok(())  => Redirect::to("/admin#scriptures"),
        Err(e)  => err_redirect("scriptures", e),
    }
}

async fn admin_scriptures_post(State(state): State<AppState>, Form(form): Form<NewScriptureForm>) -> Redirect {
    let verse_end = form.verse_end.filter(|&v| v > 0 && v != form.verse_start);
    match scripture::add(&state.pool, &Scripture {
        id:          0,
        book:        form.book.trim().to_string(),
        chapter:     form.chapter,
        verse_start: form.verse_start,
        verse_end,
        text:        form.text.trim().to_string(),
    }).await {
        Ok(())  => Redirect::to("/admin#scriptures"),
        Err(e)  => err_redirect("scriptures", e),
    }
}

async fn admin_scriptures_delete(State(state): State<AppState>, Form(form): Form<DeleteForm>) -> HandlerResult<Redirect> {
    scripture::delete(&state.pool, form.id).await?;
    Ok(Redirect::to("/admin#scriptures"))
}
