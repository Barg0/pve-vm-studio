//! The REST API under /api. The browser UI is its only client, but nothing in here
//! assumes that.

use std::{convert::Infallible, time::Duration};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse,
    },
    routing::{get, post},
    Json, Router,
};
use axum_extra::extract::CookieJar;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

use crate::{update,
    auth::{session_cookie, User, COOKIE},
    catalog,
    error::{ApiError, ApiResult},
    cis,
    fod,
    golds,
    jobs::Event,
    labs,
    linux::BakeOptions,
    pve::{Bridge, Resource, Vnet},
    settings::{self, BakeSettings},
    tls::{self, AcmeSettings, ServerSettings, TlsSettings},
    virtio,
    vms::{self, VmSpec},
    autoupdate, cas, mail, maintenance, media, names, notify, selfnet, uup, wim, windows, winpe,
    AppState,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/realms", get(realms))
        .route("/session", get(session).post(login).delete(logout))
        .route("/inventory", get(inventory))
        .route("/jobs", get(list_jobs).delete(delete_jobs))
        .route("/jobs/cluster-check", post(start_cluster_check))
        .route("/jobs/queue", get(get_queue).put(put_queue_order))
        .route("/settings/queue", get(get_queue_settings).put(put_queue_settings))
        .route("/jobs/{id}", get(get_job))
        .route("/jobs/{id}/retry", post(retry_job))
        .route("/hardware/cluster", get(hardware_cluster))
        .route("/jobs/{id}/continue", get(job_resume).post(continue_job))
        .route("/jobs/{id}/abort", post(abort_job))
        .route("/jobs/{id}/events", get(job_events))
        .route("/catalog", get(catalog_info))
        .route("/settings/bake", get(get_bake_settings).put(put_bake_settings))
        .route("/golds", get(list_golds).post(start_bake))
        .route("/golds/{id}", axum::routing::delete(remove_gold).patch(label_gold))
        .route("/golds/{id}/cis", get(gold_cis_report))
        .route("/cis/rules/{image}", get(cis_rules))
        .route("/golds/{id}/cis.html", get(gold_cis_html))
        .route("/golds/{id}/cis/grub", get(gold_cis_grub))
        .route("/cis/grub", get(cis_grub_passwords))
        .route("/vms", get(list_vms).post(start_deploy))
        .route("/vms/{id}", axum::routing::delete(remove_vm))
        .route("/settings/server", get(get_server).put(put_server))
        .route("/settings/network", get(get_network).put(put_network))
        .route("/settings/timezone", get(get_timezone).put(put_timezone))
        .route("/settings/cis", get(get_cis_site).put(put_cis_site))
        .route("/settings/cas", get(get_cas).post(post_cas))
        .route("/settings/cas/{fingerprint}", axum::routing::delete(delete_cas))
        .route("/settings/console", get(get_console).put(put_console))
        .route("/settings/region", get(get_region).put(put_region))
        .route("/pools", get(list_pools).post(create_pool))
        .route("/tags", get(list_tag_colours))
        .route("/notifications", get(list_notifications))
        .route("/winget/search", get(winget_search))
        .route("/winget/package", get(winget_package))
        .route("/tls", get(get_tls))
        .route("/tls/acme", post(start_acme))
        .route("/tls/providers/{code}", get(provider_help))
        .route("/tls/import", post(import_cert))
        .route("/tls/self-signed", post(new_self_signed))
        .route("/settings/windows", get(get_windows).put(put_windows))
        .route("/settings/fod", get(get_fod).put(put_fod))
        .route("/fod/build", post(build_fod))
        .route("/settings/worker", get(get_worker).put(put_worker))
        .route("/settings/worker/downloads", axum::routing::delete(clear_downloads))
        .route("/virtio/fetch", post(fetch_virtio))
        .route("/windows/isos", get(windows_isos).delete(delete_windows_iso))
        .route("/windows/isos/download", get(download_windows_iso))
        .route("/windows/images", get(windows_images))
        .route("/golds/windows", post(start_windows_bake))
        .route("/winpe", get(get_winpe))
        .route("/winpe/build", post(build_winpe))
        .route("/winpe/build-uup", post(build_winpe_uup))
        .route("/uup/builds", get(uup_builds))
        .route("/media/products", get(media_products))
        .route("/media/builds", get(media_builds))
        .route("/media/editions", get(media_editions))
        .route("/media/size", get(media_size))
        .route("/media/build", post(media_build))
        .route("/media/isos", get(media_isos))
        .route("/media/isos/keep-current", post(set_iso_keep_current))
        .route("/studio/version", get(studio_version))
        .route("/studio/update", post(studio_update))
        .route("/settings/update", get(get_update_settings).put(put_update_settings))
        .route("/uup/languages", get(uup_languages))
        .route("/settings/maintenance", get(get_maintenance).put(put_maintenance))
        .route("/auto-update", get(get_auto_update).put(put_auto_update))
        .route("/auto-update/check", post(check_auto_update))
        .route("/auto-update/runs/{id}", axum::routing::delete(dismiss_run))
        .route("/auto-update/runs/{id}/start", post(start_run))
        .route("/auto-update/runs/{id}/retry", post(retry_run))
        .route("/golds/{id}/keep-current", post(set_keep_current))
        .route("/settings/mail", get(get_mail).put(put_mail))
        .route("/mail/test", post(test_mail))
        .route("/mail/preview", get(mail_preview))
        .route("/settings/notify", get(get_notify).put(put_notify))
        .route("/labs", get(list_labs).post(create_lab))
        .route("/labs/{id}", get(get_lab).put(save_lab).delete(delete_lab))
        .route("/labs/{id}/deploy", post(deploy_lab))
}

// ---- session ----

#[derive(Serialize)]
struct SessionInfo {
    user: String,
    csrf: String,
    /// The build that answers, 0.1.0 (9dd4f79): an open page that loaded another one offers
    /// a reload after an update.
    build: String,
}

#[derive(Serialize, Deserialize)]
struct Realm {
    realm: String,
    #[serde(rename = "type")]
    kind: String,
    comment: Option<String>,
    default: Option<u8>,
}

/// The login page's realm picker. PVE answers this one without authentication too.
async fn realms(State(app): State<AppState>) -> ApiResult<Json<Vec<Realm>>> {
    Ok(Json(app.pve.get("/access/domains").await?))
}

async fn session(user: User) -> Json<SessionInfo> {
    Json(SessionInfo { user: user.session.user, csrf: user.session.csrf, build: update::current_label() })
}

#[derive(Deserialize)]
struct LoginForm {
    /// With the realm: "root@pam", "alice@pve".
    username: String,
    password: String,
}

async fn login(
    State(app): State<AppState>,
    jar: CookieJar,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    Json(form): Json<LoginForm>,
) -> ApiResult<impl IntoResponse> {
    if !form.username.contains('@') {
        return Err(ApiError::bad_request("the user name needs its realm, e.g. root@pam"));
    }
    let ticket = app.pve.login(&form.username, &form.password).await.map_err(|e| {
        let msg = format!("{e:#}");
        if msg.starts_with(crate::pve::LOGIN_REFUSED) {
            return ApiError::new(StatusCode::UNAUTHORIZED, "login failed");
        }
        // Nobody can sign in while PVE is not reached or not trusted - say where that is fixed.
        // HTTP/1.1 names the host in Host, HTTP/2 in the request's own authority.
        let host = uri.host().map(str::to_owned).or_else(|| headers.get(axum::http::header::HOST).and_then(|h| h.to_str().ok()).map(|h| h.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map(|(h, _)| h).unwrap_or(h).to_owned())).unwrap_or_else(|| "<studio>".into());
        let console = format!("https://{host}:{}", app.config.console_listen.port());
        tracing::warn!("sign-in of {} failed - PVE not reached: {msg}", form.username);
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            if crate::console::cert_problem(&msg) {
                format!("PVE's certificate is not trusted, so nobody can sign in. Trust it in the maintenance console: {console}")
            } else {
                format!("PVE cannot be reached, so nobody can sign in. The maintenance console shows why: {console}")
            },
        )
    })?;
    let (id, s) = app.sessions.create(ticket).await;
    tracing::info!("{} logged in", s.user);
    let jar = jar.add(session_cookie(id, !app.config.plain_http));
    Ok((jar, Json(SessionInfo { user: s.user, csrf: s.csrf, build: update::current_label() })))
}

async fn logout(State(app): State<AppState>, jar: CookieJar, user: User) -> impl IntoResponse {
    app.sessions.remove(&user.session_id).await;
    (jar.remove(COOKIE), StatusCode::NO_CONTENT)
}

// ---- inventory ----

#[derive(Serialize)]
struct Inventory {
    cluster: Option<ClusterInfo>,
    version: String,
    nodes: Vec<NodeInfo>,
    storages: Vec<Resource>,
    vnets: Vec<Vnet>,
    guests: Vec<Resource>,
    /// The node the studio reaches the PVE API through now, and how many it can fail over to.
    api_via: String,
    api_ways: usize,
}

#[derive(Serialize)]
struct ClusterInfo {
    name: String,
    quorate: bool,
    nodes: u32,
}

#[derive(Serialize)]
struct NodeInfo {
    #[serde(flatten)]
    resource: Resource,
    ip: Option<String>,
    /// The DNS name of the node's own certificate (ACME or uploaded) - the browser's links
    /// to its web UI use it, as its address would not match that certificate.
    web_name: Option<String>,
    bridges: Vec<Bridge>,
}

/// Everything the studio needs to know about the cluster, in one call.
async fn inventory(State(app): State<AppState>, user: User) -> ApiResult<Json<Inventory>> {
    user.require(&app, "/", "Sys.Audit").await?;

    let (version, status, resources) =
        tokio::try_join!(app.pve.version(), app.pve.cluster_status(), app.pve.resources())?;
    let vnets = app.pve.vnets().await;

    let cluster = status.iter().find(|s| s.kind == "cluster").map(|c| ClusterInfo {
        name: c.name.clone(),
        quorate: c.quorate == Some(1),
        nodes: c.nodes.unwrap_or(0),
    });

    let mut nodes = Vec::new();
    let mut storages = Vec::new();
    let mut guests = Vec::new();
    for r in resources {
        match r.kind.as_str() {
            "node" => {
                let name = r.node.clone().unwrap_or_default();
                let online = r.status.as_deref() == Some("online");
                // An offline node cannot list its bridges; show it without them.
                let bridges = if online { app.pve.bridges(&name).await.unwrap_or_default() } else { vec![] };
                let ip = status.iter().find(|s| s.kind == "node" && s.name == name).and_then(|s| s.ip.clone());
                let web_name = if online { app.pve.custom_cert_name(&name).await } else { None };
                nodes.push(NodeInfo { resource: r, ip, web_name, bridges });
            }
            "storage" => storages.push(r),
            "qemu" | "lxc" => guests.push(r),
            _ => {}
        }
    }
    nodes.sort_by(|a, b| a.resource.node.cmp(&b.resource.node));
    storages.sort_by(|a, b| (&a.storage, &a.node).cmp(&(&b.storage, &b.node)));
    guests.sort_by_key(|g| g.vmid);

    Ok(Json(Inventory {
        cluster,
        version: format!("{}-{}", version.version, version.release),
        nodes,
        storages,
        vnets,
        guests,
        api_via: app.pve.endpoint().label.clone(),
        api_ways: app.pve.endpoint_count(),
    }))
}

// ---- jobs ----

/// The jobs, newest first; a running one carries its progress bar as `progress`.
async fn list_jobs(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let progress = app.jobs.progress().await;
    let out: Vec<serde_json::Value> = app
        .jobs
        .list(200)
        .await?
        .into_iter()
        .map(|j| {
            let mut v = serde_json::to_value(&j).unwrap_or_default();
            if let Some(p) = progress.get(&j.id) {
                v["progress"] = serde_json::to_value(p).unwrap_or_default();
            }
            v
        })
        .collect();
    Ok(Json(out))
}

#[derive(Deserialize)]
struct JobIds {
    ids: Vec<String>,
}

/// Clears jobs from the history - a whole subject's runs at once. A running job stays, and
/// so does the log of a gold the studio keeps or of a VM that still exists in PVE.
async fn delete_jobs(State(app): State<AppState>, user: User, Json(q): Json<JobIds>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let mut deleted = 0;
    let mut kept = Vec::new();
    let live: std::collections::HashSet<(String, u32, String)> = app
        .pve
        .resources()
        .await?
        .into_iter()
        .filter(|r| r.kind == "qemu")
        .filter_map(|r| Some((r.node?, r.vmid?, r.name.unwrap_or_default().to_lowercase())))
        .collect();
    for id in &q.ids {
        let Some(job) = app.jobs.get(id).await? else { continue };
        if app.jobs.is_running(id).await || matches!(job.status.as_str(), "queued" | "running") {
            kept.push(json!({ "id": id, "why": "it is running" }));
            continue;
        }
        let gold: Option<(String,)> = sqlx::query_as("SELECT id FROM golds WHERE job_id = ? AND status != 'removed'").bind(id).fetch_optional(&app.db).await?;
        // A VM record keeps its build log only while the VM is still in PVE.
        let vm: Option<(String, String, Option<i64>)> = sqlx::query_as("SELECT name, node, vmid FROM vms WHERE job_id = ? AND status != 'removed'").bind(id).fetch_optional(&app.db).await?;
        let vm = match vm {
            Some((name, node, Some(vmid))) if live.contains(&(node.clone(), vmid as u32, name.to_lowercase())) => Some((name,)),
            _ => None,
        };
        if let Some((g,)) = gold {
            kept.push(json!({ "id": id, "why": format!("it is the bake log of gold {g}") }));
        } else if let Some((v,)) = vm {
            kept.push(json!({ "id": id, "why": format!("it is the build log of {v}") }));
        } else {
            app.jobs.delete(id).await?;
            deleted += 1;
        }
    }
    Ok(Json(json!({ "deleted": deleted, "kept": kept })))
}

/// Runs a job again with what it ran with - for the jobs whose parameters say everything:
/// Windows media, WinPE, virtio-win, the cluster check. Bakes and VM builds are retried
/// from their own blades (the gold's Rebake, Deploy), where the form shows what goes in.
/// A job of this kind is running already with params[key] == value (two builds of the same
/// thing would download into the same cache at the same time).
async fn already_running(app: &AppState, kind: &str, key: &str, value: &str) -> ApiResult<()> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT title, params FROM jobs WHERE status IN ('queued', 'running') AND kind = ?")
        .bind(kind)
        .fetch_all(&app.db)
        .await?;
    for (title, params) in rows {
        let p: serde_json::Value = serde_json::from_str(&params).unwrap_or_default();
        if p[key].as_str().is_some_and(|v| v.eq_ignore_ascii_case(value)) {
            return Err(ApiError::new(StatusCode::CONFLICT, format!("{title} is running or queued already - wait for it, or abort it")));
        }
    }
    Ok(())
}

/// The queue now: the limit, why it holds, each queued job's place and reason.
async fn get_queue(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    Ok(Json(app.jobs.queue()))
}

#[derive(Deserialize)]
struct QueueOrder {
    order: Vec<String>,
}

/// A new order for the queued jobs (Jobs → Queue, dragged).
async fn put_queue_order(State(app): State<AppState>, user: User, Json(q): Json<QueueOrder>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    app.jobs.reorder(&q.order).await?;
    Ok(Json(app.jobs.queue()))
}

async fn get_queue_settings(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: crate::jobs::QueueSettings = settings::load(&app.db, "queue").await?;
    Ok(Json(s))
}

async fn put_queue_settings(State(app): State<AppState>, user: User, Json(s): Json<crate::jobs::QueueSettings>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if s.limit > 64 {
        return Err(ApiError::bad_request("at most 64 jobs at a time"));
    }
    settings::save(&app.db, "queue", &s).await?;
    app.jobs.set_limit(s.limit as usize);
    Ok(StatusCode::NO_CONTENT)
}

/// Asks a running job to stop: it ends at its next check and cleans up like a failed one.
async fn abort_job(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    if !app.jobs.abort(&id, &user.session.user).await {
        return Err(ApiError::bad_request("this job is not running"));
    }
    Ok(StatusCode::ACCEPTED)
}

async fn retry_job(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<axum::response::Response> {
    let job = app.jobs.get(&id).await?.ok_or_else(|| ApiError::not_found("no such job"))?;
    if app.jobs.is_running(&id).await {
        return Err(ApiError::bad_request("this job is still running"));
    }
    let p: serde_json::Value = serde_json::from_str(&job.params).unwrap_or_default();
    let s = |k: &str| p[k].as_str().unwrap_or_default().to_owned();
    let r = match job.kind.as_str() {
        "media" => {
            let editions = p["editions"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(str::to_owned)).collect();
            media_build(State(app), user, Json(MediaBuild { product: s("media"), uuid: s("uuid"), build: s("build"), lang: s("lang"), editions })).await?.into_response()
        }
        "winpe" if !s("uup").is_empty() => build_winpe_uup(State(app), user, Json(UupWinPe { uuid: s("uup"), lang: s("lang"), build: s("build") })).await?.into_response(),
        "winpe" => build_winpe(State(app), user, Json(IsoQuery { volid: s("iso") })).await?.into_response(),
        "virtio" => fetch_virtio(State(app), user).await?.into_response(),
        "fod" => build_fod(State(app), user, Json(FodBuild { slot: s("fod") })).await?.into_response(),
        "cluster-check" => start_cluster_check(State(app), user).await?.into_response(),
        other => return Err(ApiError::bad_request(format!("a {other} job is retried from its own page"))),
    };
    Ok(r)
}

/// The maintenance console's "Rebuild last WinPE / Windows media" (a request file the
/// studio picks up, console::take_requests): the newest build of that kind again, with its
/// own parameters. Only builds from Microsoft's files - a WinPE from an ISO is retried in
/// the studio.
pub async fn rebuild_last(app: &AppState, kind: &str, by: &str) -> ApiResult<String> {
    let row: Option<(String, String)> = sqlx::query_as("SELECT id, params FROM jobs WHERE kind = ? ORDER BY created_at DESC LIMIT 1")
        .bind(kind)
        .fetch_optional(&app.db)
        .await?;
    let (id, params) = row.ok_or_else(|| ApiError::bad_request(format!("no {kind} build to repeat yet")))?;
    if app.jobs.is_running(&id).await {
        return Err(ApiError::bad_request("that build is still running"));
    }
    let p: serde_json::Value = serde_json::from_str(&params).unwrap_or_default();
    let s = |k: &str| p[k].as_str().unwrap_or_default().to_owned();
    match kind {
        "media" => {
            let editions = p["editions"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(str::to_owned)).collect();
            spawn_media_build(app, by, MediaBuild { product: s("media"), uuid: s("uuid"), build: s("build"), lang: s("lang"), editions }, json!({})).await
        }
        "winpe" if !s("uup").is_empty() => spawn_winpe_uup(app, by, &s("uup"), &s("lang"), &s("build")).await,
        "winpe" => Err(ApiError::bad_request("the last WinPE was built from an ISO - repeat it in the studio (Jobs → Retry)")),
        other => Err(ApiError::bad_request(format!("{other} builds are not repeated from the console"))),
    }
}

/// What the nodes' processors are, and what "auto" makes of them (VM settings → Hardware
/// defaults): the CPU type and why, a generic type's security flags, the CPU types PVE offers.
async fn hardware_cluster(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let nodes = crate::hardware::cluster(&app.pve).await?;
    let (cpu, why) = crate::hardware::pick_cpu(&nodes);
    #[derive(Deserialize)]
    struct Model {
        name: String,
        #[serde(default)]
        vendor: String,
        #[serde(default)]
        custom: u8,
    }
    let models: Vec<Model> = match nodes.first() {
        Some(n) => app.pve.get(&format!("/nodes/{}/capabilities/qemu/cpu", crate::pve::enc(&n.node))).await.unwrap_or_default(),
        None => vec![],
    };
    let vendor = nodes.first().map(|n| n.vendor.clone()).unwrap_or_default();
    let mut names: Vec<serde_json::Value> = models
        .into_iter()
        .filter(|m| m.custom == 1 || m.vendor == vendor || m.name.starts_with("x86-64-v") || m.name == "host")
        .map(|m| json!({ "name": m.name, "custom": m.custom == 1, "vendor": m.vendor }))
        .collect();
    names.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let same = nodes.windows(2).all(|w| w[0].model == w[1].model);
    Ok(Json(json!({
        "nodes": nodes,
        "auto": { "cpu": cpu, "why": why, "flags": crate::hardware::security_flags(&nodes, "x86-64-v3") },
        "sameCpu": same,
        "nestedFlag": crate::hardware::nested_flag(&app.pve).await,
        "models": names,
    })))
}

/// What an interrupted or failed media build left to continue from: its work folder's
/// checkpoint, else the downloads (whole files and a cut-off one). Null: nothing - Retry.
async fn resume_of(app: &AppState, job: &crate::jobs::JobRow) -> Option<serde_json::Value> {
    if job.kind != "media" || !["failed", "interrupted"].contains(&job.status.as_str()) || app.jobs.is_running(&job.id).await {
        return None;
    }
    let p: serde_json::Value = serde_json::from_str(&job.params).unwrap_or_default();
    let work = app.config.data_dir.join("work");
    if let Some(run) = p["run"].as_str()
        && let Some(c) = media::Checkpoint::load(&work.join(format!("media-{run}"))).await
    {
        return Some(json!({ "run": run, "label": c.done() }));
    }
    let (mut whole, mut part) = (0usize, 0u64);
    if let Some(uuid) = p["uuid"].as_str().filter(|u| !u.is_empty() && !u.contains('/') && !u.contains(".."))
        && let Ok(mut rd) = tokio::fs::read_dir(work.join("uup-files").join(uuid)).await
    {
        while let Ok(Some(e)) = rd.next_entry().await {
            let len = e.metadata().await.map(|m| m.len()).unwrap_or(0);
            if e.file_name().to_string_lossy().ends_with(".part") { part += len } else { whole += 1 }
        }
    }
    (whole > 0 || part > 0).then(|| {
        json!({ "label": format!("{whole} downloaded file(s) kept{}", if part > 0 { format!(", one cut off at {:.2} GB", part as f64 / 1e9) } else { String::new() }) })
    })
}

async fn job_resume(State(app): State<AppState>, _user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    let job = app.jobs.get(&id).await?.ok_or_else(|| ApiError::not_found("no such job"))?;
    Ok(Json(resume_of(&app, &job).await))
}

/// Continue: the build again with the same settings, in the interrupted run's work folder -
/// the stages it finished are skipped, the downloads it has are kept.
async fn continue_job(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<axum::response::Response> {
    let job = app.jobs.get(&id).await?.ok_or_else(|| ApiError::not_found("no such job"))?;
    let Some(r) = resume_of(&app, &job).await else {
        return Err(ApiError::bad_request("nothing of this job is kept - Retry starts it again"));
    };
    user.require(&app, "/vms", "VM.Allocate").await?;
    let p: serde_json::Value = serde_json::from_str(&job.params).unwrap_or_default();
    let s = |k: &str| p[k].as_str().unwrap_or_default().to_owned();
    let editions = p["editions"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(str::to_owned)).collect();
    let mut extra = json!({ "continues": job.id });
    if let Some(run) = r["run"].as_str() {
        extra["run"] = json!(run);
    }
    let q = MediaBuild { product: s("media"), uuid: s("uuid"), build: s("build"), lang: s("lang"), editions };
    let id = spawn_media_build(&app, &user.session.user, q, extra).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": id }))).into_response())
}

async fn get_job(State(app): State<AppState>, _user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    let job = app.jobs.get(&id).await?.ok_or_else(|| ApiError::not_found("no such job"))?;
    Ok(Json(job))
}

/// The job's log as Server-Sent Events: everything so far, then live lines, then one
/// "status" event when it ends.
async fn job_events(
    State(app): State<AppState>,
    _user: User,
    Path(id): Path<String>,
) -> ApiResult<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>> {
    app.jobs.get(&id).await?.ok_or_else(|| ApiError::not_found("no such job"))?;
    let (lines, progress, feed) = app.jobs.watch(&id).await?;

    let (tx, rx) = mpsc::channel::<Event>(256);
    tokio::spawn(async move {
        for (n, text) in lines.into_iter().enumerate() {
            if tx.send(Event::Line { n, text }).await.is_err() {
                return;
            }
        }
        if let Some(p) = progress
            && tx.send(p).await.is_err()
        {
            return;
        }
        if let Some(mut feed) = feed {
            loop {
                match feed.recv().await {
                    Ok(ev) => {
                        let done = matches!(ev, Event::Status { .. });
                        if tx.send(ev).await.is_err() || done {
                            return;
                        }
                    }
                    // Too slow to keep up with a burst (cloud-init's output): the lines in
                    // between are skipped for this watcher - the file has them - and the
                    // stream goes on, so the final status still arrives.
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        let _ = tx.send(Event::Line { n: 0, text: format!("… {missed} line(s) skipped - the full log is kept in the job") }).await;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
        // Finished before we started watching, or ended between snapshot and subscribe.
        if let Ok(Some(job)) = app.jobs.get(&id).await {
            let _ = tx.send(Event::Status { status: job.status, error: job.error }).await;
        }
    });

    let stream = futures::StreamExt::map(ReceiverStream::new(rx), |ev| {
        let name = match ev {
            Event::Line { .. } => "line",
            Event::Progress { .. } => "progress",
            Event::Status { .. } => "status",
        };
        Ok(SseEvent::default().event(name).json_data(&ev).expect("event serializes"))
    });
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

/// A read-only job that walks the cluster the way a bake will: proves the token, the
/// runner and the live log end to end before anything real depends on them.
async fn start_cluster_check(State(app): State<AppState>, user: User) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/", "Sys.Audit").await?;
    let pve = app.pve.clone();
    let id = app
        .jobs
        .spawn("cluster-check", "Cluster check", &user.session.user, json!({}), move |log| cluster_check(pve, log))
        .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": id }))))
}

/// The cluster check's work - also what a queued one runs after a restart.
pub(crate) async fn cluster_check(pve: crate::pve::Pve, log: crate::jobs::JobLog) -> anyhow::Result<()> {
    let v = pve.version().await?;
    log.info(format!("Proxmox VE {}-{}, reached with the studio's token", v.version, v.release)).await;

    let status = pve.cluster_status().await?;
    match status.iter().find(|s| s.kind == "cluster") {
        Some(c) => {
            log.info(format!(
                "Cluster {}: {} node(s), {}",
                c.name,
                c.nodes.unwrap_or(0),
                if c.quorate == Some(1) { "quorate" } else { "NOT quorate" }
            ))
            .await
        }
        None => log.info("Single node, no cluster").await,
    }

    let resources = pve.resources().await?;
    for n in resources.iter().filter(|r| r.kind == "node") {
        let name = n.node.as_deref().unwrap_or("?");
        if n.status.as_deref() != Some("online") {
            log.warn(format!("Node {name}: offline")).await;
            continue;
        }
        log.info(format!(
            "Node {name}: {} CPUs, {} of {} GiB RAM in use",
            n.maxcpu.unwrap_or(0.0),
            gib(n.mem),
            gib(n.maxmem)
        ))
        .await;
        for b in pve.bridges(name).await? {
            log.info(format!("  bridge {}{}", b.iface, b.cidr.map(|c| format!(" ({c})")).unwrap_or_default()))
                .await;
        }
        for s in resources.iter().filter(|r| r.kind == "storage" && r.node.as_deref() == Some(name)) {
            let content = s.content.as_deref().unwrap_or("");
            log.info(format!(
                "  storage {} [{}]: {} of {} GiB free, holds {}{}",
                s.storage.as_deref().unwrap_or("?"),
                s.plugintype.as_deref().unwrap_or("?"),
                gib(s.maxdisk.zip(s.disk).map(|(m, d)| m.saturating_sub(d))),
                gib(s.maxdisk),
                content,
                if s.shared == Some(1) { ", shared" } else { "" }
            ))
            .await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    let vnets = pve.vnets().await;
    log.info(format!("{} SDN VNet(s)", vnets.len())).await;

    let templates = resources.iter().filter(|r| r.kind == "qemu" && r.template == Some(1)).count();
    let vms = resources.iter().filter(|r| r.kind == "qemu" && r.template != Some(1)).count();
    log.info(format!("{vms} VM(s), {templates} template(s)")).await;
    log.ok("Cluster check done").await;
    Ok(())
}

fn gib(bytes: Option<u64>) -> String {
    format!("{:.1}", bytes.unwrap_or(0) as f64 / (1u64 << 30) as f64)
}

// ---- catalog, settings ----

/// What new bakes and Windows media downloads preselect (Studio settings → Region
/// preselection). Only a starting point - every form can still change it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RegionPrefs {
    pub language: String,
    pub locale: String,
    pub keyboard: String,
    /// IANA, "Europe/Berlin"; Windows bakes get the Windows name for it.
    pub timezone: String,
}

async fn get_region(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let r: RegionPrefs = settings::load(&app.db, "region").await?;
    Ok(Json(r))
}

async fn put_region(State(app): State<AppState>, user: User, Json(r): Json<RegionPrefs>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let tag = |s: &str| s.is_empty() || (s.len() <= 16 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    let tz = |s: &str| s.is_empty() || (s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || "/_-+".contains(c)));
    if !tag(&r.language) || !tag(&r.locale) || !tag(&r.keyboard) || !tz(&r.timezone) {
        return Err(ApiError::bad_request("not a language tag or time zone"));
    }
    settings::save(&app.db, "region", &r).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The images that can be baked, the gold features, and the region data for the menus.
async fn catalog_info(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let parse = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap_or_default();
    let locales = parse(catalog::LOCALES);
    // Only what the menus show: tag -> display name.
    let names: serde_json::Map<String, serde_json::Value> = locales["locales"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), v["languageName"].clone()))
                .collect()
        })
        .unwrap_or_default();
    let zones: Vec<serde_json::Value> = parse(catalog::TIMEZONES)["zones"]
        .as_array()
        .map(|a| a.iter().map(|z| json!({ "id": z["id"], "offset": z["offsetMinutes"] })).collect())
        .unwrap_or_default();
    let mut region = parse(catalog::LINUX_REGION)["defaults"].clone();
    let pre: RegionPrefs = settings::load(&app.db, "region").await.unwrap_or_default();
    for (k, v) in [("language", &pre.language), ("locale", &pre.locale), ("keyboard", &pre.keyboard), ("timeZone", &pre.timezone)] {
        if !v.is_empty() {
            region[k] = json!(v);
        }
    }
    let tz = region["timeZone"].as_str().unwrap_or("").to_owned();
    if !tz.is_empty() {
        region["windowsTimeZone"] = json!(windows::windows_tz_for(&tz));
    }
    let cis_images: serde_json::Map<String, serde_json::Value> = cis::BENCHMARKS
        .iter()
        .flat_map(|b| b.images.iter().map(move |i| ((*i).to_owned(), json!({ "name": b.name, "version": b.version }))))
        .collect();
    Ok(Json(json!({
        "linux": catalog::LINUX,
        "features": catalog::FEATURES,
        "mirrors": catalog::APT_MIRRORS,
        "cis": cis_images,
        "region": region,
        "locales": names,
        "timezones": zones,
    })))
}

#[derive(Deserialize, Default)]
struct BakeNodeQuery {
    #[serde(default)]
    node: Option<String>,
}

/// The bake settings, what "auto" resolves to, and the disk storages of the node - the
/// resolved one, or `?node=` for a bake the form moves to another node.
async fn get_bake_settings(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<BakeNodeQuery>) -> ApiResult<impl IntoResponse> {
    let s: BakeSettings = settings::load(&app.db, "bake").await?;
    // What "auto" currently resolves to, so the page can show it.
    let resolved = s.resolve(&app.pve).await.map_err(|e| format!("{e:#}"));
    let disk_node = q.node.filter(|n| !n.is_empty()).or_else(|| resolved.as_ref().ok().map(|p| p.node.clone()));
    let disks = match &disk_node {
        Some(n) => settings::disk_storages(&app.pve, n).await.unwrap_or_default(),
        None => vec![],
    };
    Ok(Json(json!({
        "settings": s,
        "resolved": resolved.as_ref().ok(),
        "problem": resolved.err(),
        "disk_storages": disks,
    })))
}

async fn put_bake_settings(
    State(app): State<AppState>,
    user: User,
    Json(s): Json<BakeSettings>,
) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    // Refused when it does not resolve - a bake would only fail later.
    s.resolve(&app.pve).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    s.linux_pool().map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    settings::save(&app.db, "bake", &s).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- golds ----

/// The golds, each with its language, how many VMs were built from it (`used_by` - a
/// linked clone needs its gold), and which designed VMs in every lab would build from it
/// today (`picked_by`, "lab: vm" - Build-Vms' Show golds).
async fn list_golds(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let usage = golds::usage(&app.db, &app.pve).await?;
    let rows = golds::list(&app.db).await?;
    let mut picked: std::collections::HashMap<String, Vec<String>> = Default::default();
    for l in labs::list(&app.db).await.unwrap_or_default() {
        let Ok(Some(full)) = labs::get(&app.db, &l.id).await else { continue };
        let state: serde_json::Value = serde_json::from_str(&full.state).unwrap_or_default();
        for s in state["servers"].as_array().into_iter().flatten() {
            let str_of = |k: &str| s[k].as_str().unwrap_or("");
            if let Some(g) = golds::resolve(&rows, str_of("imageId"), str_of("goldLanguage"), str_of("goldId"), str_of("goldRelease"), s["goldCis"].as_u64().unwrap_or(0) as u8) {
                picked.entry(g.id.clone()).or_default().push(format!("{}: {}", full.name, str_of("name")));
            }
        }
    }
    // A gold from before schema 2 kept only "26100"; the ISO it came from, if the studio
    // has read it, still says which cumulative update that was.
    let mut full_build: std::collections::HashMap<String, String> = Default::default();
    for g in rows.iter().filter(|g| g.os == "windows") {
        let m: serde_json::Value = serde_json::from_str(&g.manifest).unwrap_or_default();
        if m["build"].as_str().is_some_and(|b| b.contains('.')) {
            continue;
        }
        let iso = m["sourceMedia"].as_str().or_else(|| m["sourceIso"].as_str()).unwrap_or("");
        let (Some(path), Some(index)) = (iso_path(&app, iso), m["imageIndex"].as_u64()) else { continue };
        if let Some(images) = wim::cached(&path, &app.config.data_dir.join("wim-cache.json")).await
            && let Some(i) = images.iter().find(|i| u64::from(i.index) == index && !i.version.is_empty())
        {
            full_build.insert(g.id.clone(), i.version.clone());
        }
    }
    // Microsoft's 2011 Secure Boot certificates expired in June 2026: an EFI disk created
    // before pve-edk2-firmware 4.2025.05 holds only those and refuses loaders signed with the
    // 2023 ones. PVE marks a current disk ms-cert=2023k (qm "Secure Boot Certificate Expiration").
    let mut old_certs = std::collections::HashSet::new();
    for g in rows.iter().filter(|g| g.os == "windows" && g.status == "ready") {
        if let Some(vmid) = g.vmid
            && let Ok(cfg) = app.pve.vm_config(&g.node, vmid as u32).await
            && cfg.get("efidisk0").and_then(|v| v.as_str()).is_some_and(|e| !e.contains("ms-cert=2023"))
        {
            old_certs.insert(g.id.clone());
        }
    }
    let out: Vec<serde_json::Value> = rows
        .iter()
        .map(|g| {
            let mut v = serde_json::to_value(g).unwrap_or_default();
            if old_certs.contains(&g.id) {
                v["old_secure_boot_certs"] = json!(true);
            }
            if let Some(b) = full_build.get(&g.id) {
                v["build_full"] = json!(b);
            }
            v["language"] = json!(golds::language(g));
            // The studio's names for it - the page shows these, never builds its own.
            v["name_short"] = json!(names::gold(g));
            let m: serde_json::Value = serde_json::from_str(&g.manifest).unwrap_or_default();
            if let Some(e) = m["editionId"].as_str() {
                v["edition_name"] = json!(names::edition(e, m["installationType"].as_str().unwrap_or("")));
            }
            // The Insider channel it was baked from, by its ISO's name (outlives the ISO).
            let iso = serde_json::from_str::<windows::WinBakeOptions>(&g.options).map(|o| o.iso).unwrap_or_default();
            v["channel"] = json!(uup::insider_of_iso(&iso).map(|p| p.channel()).unwrap_or(""));
            v["build_version"] = json!(golds::build_version(g));
            v["used_by"] = json!(usage.get(&g.id).copied().unwrap_or(0));
            v["picked_by"] = json!(picked.get(&g.id).cloned().unwrap_or_default());
            v
        })
        .collect();
    Ok(Json(out))
}

#[derive(Deserialize)]
struct GoldLabel {
    label: String,
}

/// Sets a gold's label - the one thing about a gold that is edited after the bake.
async fn label_gold(State(app): State<AppState>, user: User, Path(id): Path<String>, Json(req): Json<GoldLabel>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    if req.label.chars().count() > 80 {
        return Err(ApiError::bad_request("a label is at most 80 characters"));
    }
    golds::set_label(&app.db, &id, &req.label).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct BakeRequest {
    image: String,
    #[serde(flatten)]
    options: BakeOptions,
}

async fn start_bake(
    State(app): State<AppState>,
    user: User,
    Json(req): Json<BakeRequest>,
) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let img = catalog::linux(&req.image).ok_or_else(|| ApiError::bad_request(format!("unknown image {}", req.image)))?;
    if let Some(bad) = req.options.features.iter().find(|f| !catalog::FEATURES.iter().any(|x| x.id == f.as_str())) {
        return Err(ApiError::bad_request(format!("unknown feature {bad}")));
    }
    // Static bake addresses: this bake takes the first one no running Linux bake holds (two VMs
    // with one address would both lose their network).
    let bs: BakeSettings = req.options.placement_over(&settings::load(&app.db, "bake").await?);
    // Held until this bake's gold row (and with it its address) is recorded.
    static PICK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _pick = PICK.lock().await;
    let mut req = req;
    if let Some((pool, _)) = bs.linux_pool().map_err(|e| ApiError::bad_request(format!("{e:#}")))? {
        let taken: Vec<String> = golds::list(&app.db)
            .await?
            .iter()
            .filter(|g| g.os == "linux" && g.status == "baking")
            .filter_map(|g| serde_json::from_str::<BakeOptions>(&g.options).ok().and_then(|o| o.bake_address))
            .collect();
        let free = pool.iter().map(|a| a.to_string()).find(|a| !taken.contains(a)).ok_or_else(|| {
            ApiError::new(StatusCode::CONFLICT, format!("all {} bake addresses are in use by running bakes - wait for one, or widen the range under Media", pool.len()))
        })?;
        req.options.bake_address = Some(free);
    }
    // Ubuntu's and Debian's country mirrors serve http only; CIS wants every apt source on
    // https (1.2.1.x) - the two cannot both be had.
    if req.options.cis_level(img.id) > 0 && req.options.mirror_uri(img).is_some() {
        return Err(ApiError::bad_request("a country mirror serves http only and CIS needs https apt sources - keep the default mirror for a CIS gold"));
    }
    if let Some(c) = &req.options.cis
        && c.level > 0
    {
        if c.level > 2 {
            return Err(ApiError::bad_request("CIS is Level 1 or Level 2 Server"));
        }
        if cis::benchmark_for(img.id).is_none() {
            return Err(ApiError::bad_request(format!("the studio has no CIS benchmark for {}", img.name)));
        }
        let id_ok = |id: &str| !id.is_empty() && id.len() <= 16 && id.chars().all(|ch| ch.is_ascii_digit() || ch == '.');
        if let Some(e) = c.exceptions.iter().find(|e| !id_ok(&e.id) || e.reason.trim().is_empty() || e.reason.len() > 300) {
            return Err(ApiError::bad_request(format!("CIS exception '{}': a recommendation number and a reason", e.id)));
        }
    }
    if let Some(c) = &mut req.options.cis {
        c.site = settings::load(&app.db, "cis_site").await?;
    }
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;

    let gold_id = golds::new_build_id(&app.db, &app.pve).await?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    sqlx::query(
        "INSERT INTO golds (id, image_id, os, name, node, storage, status, options, created_at) \
         VALUES (?, ?, 'linux', ?, '', '', 'baking', ?, ?)",
    )
    .bind(&gold_id)
    .bind(img.id)
    .bind(golds::working_name(&gold_id))
    .bind(serde_json::to_string(&req.options).unwrap_or_default())
    .bind(&now)
    .execute(&app.db)
    .await?;

    let ctx = app.bake_ctx();
    let gid = gold_id.clone();
    let opts = req.options.clone();
    let job = app
        .jobs
        .spawn(
            "bake",
            &format!("Bake {}", names::gold_from(img.id, "", "", &gold_id, false, img.name)),
            &user.session.user,
            json!({ "image": img.id, "gold": gold_id, "options": req.options }),
            move |log| golds::bake_linux(ctx, log, gid, img, opts, bake),
        )
        .await?;
    sqlx::query("UPDATE golds SET job_id = ? WHERE id = ?").bind(&job).bind(&gold_id).execute(&app.db).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job, "gold": gold_id }))))
}

// ---- CIS reports ----

fn gold_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

async fn read_cis(app: &AppState, id: &str) -> ApiResult<serde_json::Value> {
    if !gold_id_ok(id) {
        return Err(ApiError::bad_request("not a gold id"));
    }
    let raw = tokio::fs::read(cis::report_path(&app.config.data_dir, id)).await.map_err(|_| ApiError::not_found("this gold has no CIS report"))?;
    serde_json::from_slice(&raw).map_err(|e| ApiError::from(anyhow::anyhow!("reading the CIS report: {e}")))
}

/// A gold's CIS report: every rule with its status and evidence. ?download=1 as a file.
async fn gold_cis_report(State(app): State<AppState>, _user: User, Path(id): Path<String>, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>) -> ApiResult<axum::response::Response> {
    let v = read_cis(&app, &id).await?;
    let mut resp = Json(v).into_response();
    if q.get("download").is_some_and(|d| d == "1") {
        resp.headers_mut().insert(axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"cis-{id}.json\"").parse().unwrap());
    }
    Ok(resp)
}

/// A benchmark's rules as the studio runs them - the bake form's rules overlay.
async fn cis_rules(_user: User, Path(image): Path<String>) -> ApiResult<Json<serde_json::Value>> {
    if let Some(b) = cis::win_benchmark_for(&image) {
        return Ok(Json(json!({ "benchmark": b.name, "version": b.version, "rules": cis::win_rules(b) })));
    }
    let b = cis::benchmark_for(&image).ok_or_else(|| ApiError::not_found(format!("no CIS benchmark for {image}")))?;
    Ok(Json(json!({ "benchmark": b.name, "version": b.version, "rules": cis::rules(b) })))
}

/// The report as one HTML page, for an auditor without the studio.
async fn gold_cis_html(State(app): State<AppState>, _user: User, Path(id): Path<String>) -> ApiResult<axum::response::Response> {
    let v = read_cis(&app, &id).await?;
    let mut resp = axum::response::Html(cis::html(&v, &id)).into_response();
    resp.headers_mut().insert(axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"cis-{id}.html\"").parse().unwrap());
    Ok(resp)
}

/// The GRUB password a CIS bake set (editing the boot menu needs it) - for admins only.
async fn gold_cis_grub(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if !gold_id_ok(&id) {
        return Err(ApiError::bad_request("not a gold id"));
    }
    let pw = tokio::fs::read_to_string(cis::grub_path(&app.config.data_dir, &id)).await.map_err(|_| ApiError::not_found("no GRUB password kept for this gold"))?;
    Ok(Json(json!({ "user": "root", "password": pw.trim() })))
}

/// Every GRUB password a CIS bake kept, for the Passwords blade - for admins only. One per
/// gold; the VMs from it share it (the boot menu is the gold's).
async fn cis_grub_passwords(State(app): State<AppState>, user: User) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let mut out = Vec::new();
    for g in golds::list(&app.db).await? {
        let Ok(pw) = tokio::fs::read_to_string(cis::grub_path(&app.config.data_dir, &g.id)).await else { continue };
        let m: serde_json::Value = serde_json::from_str(&g.manifest).unwrap_or_default();
        let vms: Vec<(String,)> = sqlx::query_as("SELECT name FROM vms WHERE gold_id = ? AND status != 'removed' ORDER BY name").bind(&g.id).fetch_all(&app.db).await?;
        out.push(json!({
            "gold": g.id, "name": g.name, "image_id": g.image_id, "status": g.status, "created_at": g.created_at,
            "level": m["cis"]["level"], "user": "root", "password": pw.trim(),
            "vms": vms.into_iter().map(|(n,)| n).collect::<Vec<_>>(),
        }));
    }
    Ok(Json(out))
}

async fn remove_gold(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let gold = golds::get(&app.db, &id).await?.ok_or_else(|| ApiError::not_found("no such gold"))?;
    if gold.status == "baking" {
        return Err(ApiError::bad_request("this gold is still baking"));
    }
    let used = golds::usage(&app.db, &app.pve).await?.get(&gold.id).copied().unwrap_or(0);
    if used > 0 {
        return Err(ApiError::bad_request(format!("{used} VM(s) in PVE are linked clones of {} - PVE keeps a template while a clone uses it; remove those VMs in PVE first", gold.name)));
    }
    let (pve, db, data) = (app.pve.clone(), app.db.clone(), app.config.data_dir.clone());
    let title = format!("Remove {}", names::gold(&gold));
    let job = app
        .jobs
        .spawn("remove-gold", &title, &user.session.user, json!({ "gold": id }), move |log| remove_gold_job(pve, db, data, gold, log))
        .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job }))))
}

/// Removes a gold: the job's work, also after a restart.
pub(crate) async fn remove_gold_job(pve: crate::pve::Pve, db: sqlx::SqlitePool, data: std::path::PathBuf, gold: golds::GoldRow, log: crate::jobs::JobLog) -> anyhow::Result<()> {
    golds::remove(&pve, &db, &gold, &log).await?;
    cis::remove(&data, &gold.id).await;
    Ok(())
}

// ---- VMs ----

/// The studio's VMs, with what PVE says about each right now.
/// The design card a VM row was built from; empty for rows from before cards were recorded.
fn vm_card(v: &vms::VmRow) -> String {
    serde_json::from_str::<serde_json::Value>(&v.spec).ok().and_then(|s| s["card"].as_str().map(str::to_owned)).unwrap_or_default()
}

async fn list_vms(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let mut rows = vms::list(&app.db).await?;
    let listed = app.pve.resources().await;
    // Only an answer from PVE can say a VM is gone; without one every VM just reads "missing".
    if let Ok(res) = &listed {
        let gone = vms::mark_gone(&app.db, &rows, res).await?;
        rows.retain(|v| !gone.contains(&v.id));
    }
    let res = listed.unwrap_or_default();
    let out: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|v| {
            let live = v.vmid.and_then(|id| res.iter().find(|r| vms::is_same_vm(r, &v.name, id)));
            let spec: serde_json::Value = serde_json::from_str(&v.spec).unwrap_or_default();
            // A VM migrated to another node is still the same VM: PVE says where it runs now.
            let node = live.and_then(|l| l.node.clone()).unwrap_or_else(|| v.node.clone());
            json!({
                "id": v.id, "name": v.name, "lab": v.lab_id, "gold": v.gold_id, "node": node,
                "vmid": v.vmid, "status": v.status, "ip": v.ip, "job_id": v.job_id,
                "created_at": v.created_at, "card": vm_card(&v), "spec": spec,
                "power": live.and_then(|l| l.status.clone()).unwrap_or_else(|| "missing".into()),
                "cpu": live.and_then(|l| l.cpu), "mem": live.and_then(|l| l.mem), "maxmem": live.and_then(|l| l.maxmem),
                "uptime": live.and_then(|l| l.uptime),
            })
        })
        .collect();
    Ok(Json(out))
}

async fn start_deploy(State(app): State<AppState>, user: User, Json(spec): Json<VmSpec>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    spec.validate().map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let gold = golds::get(&app.db, &spec.gold).await?.ok_or_else(|| ApiError::bad_request("unknown gold"))?;
    if gold.status != "ready" {
        return Err(ApiError::bad_request(format!("gold {} is not ready", gold.name)));
    }
    let taken: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM vms WHERE name = ? AND status IN ('building', 'ready')")
        .bind(&spec.name)
        .fetch_one(&app.db)
        .await?;
    if taken.0 > 0 {
        return Err(ApiError::bad_request(format!("the studio already has a VM named {}", spec.name)));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    sqlx::query("INSERT INTO vms (id, name, lab_id, gold_id, status, spec, created_at) VALUES (?, ?, ?, ?, 'building', ?, ?)")
        .bind(&id)
        .bind(&spec.name)
        .bind(&spec.lab)
        .bind(&spec.gold)
        .bind(serde_json::to_string(&spec).unwrap_or_default()) // the password is skipped
        .bind(&now)
        .execute(&app.db)
        .await?;
    let (pve, db, work) = (app.pve.clone(), app.db.clone(), app.config.data_dir.join("work"));
    let (vid, sp) = (id.clone(), spec.clone());
    let job = app
        .jobs
        .spawn("deploy", &format!("Build {}", spec.name), &user.session.user, json!({ "vm": id, "name": spec.name, "gold": spec.gold }), move |log| {
            vms::deploy(pve, db, work, log, vid, sp)
        })
        .await?;
    sqlx::query("UPDATE vms SET job_id = ? WHERE id = ?").bind(&job).bind(&id).execute(&app.db).await?;
    keep_deploy_secrets(&app, &job, &spec).await;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job, "vm": id }))))
}

/// A deploy that waits in the queue keeps its passwords where a restart finds them (a file
/// only the studio reads); one that started has them in memory and needs no file.
async fn keep_deploy_secrets(app: &AppState, job: &str, spec: &VmSpec) {
    if app.jobs.queued_ids().await.iter().any(|q| q == job)
        && let Err(e) = app.jobs.keep_secret(job, &spec.secrets()).await
    {
        tracing::warn!("keeping the queued deploy's passwords for a restart: {e:#}");
    }
}

/// Clears a VM from the studio's view: the record is set aside ("cleared"), the VM in
/// Proxmox VE is never touched. The studio deletes no VM it has handed over - deleting a
/// production VM stays a deliberate act in PVE, under its permissions and confirmations.
async fn remove_vm(State(app): State<AppState>, _user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    let vm = vms::get(&app.db, &id).await?.ok_or_else(|| ApiError::not_found("no such VM"))?;
    if vm.status == "building" {
        return Err(ApiError::bad_request("this VM is still being built"));
    }
    sqlx::query("UPDATE vms SET status = 'cleared' WHERE id = ?").bind(&id).execute(&app.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- the studio's name and certificate ----

/// Studio-level changes (name, certificate) are for PVE administrators.
async fn require_admin(app: &AppState, user: &User) -> ApiResult<()> {
    user.require(app, "/", "Sys.Modify").await
}

async fn get_server(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: ServerSettings = settings::load(&app.db, "server").await?;
    Ok(Json(json!({ "settings": s, "suggested": tls::local_names("") })))
}

/// The studio's time zone - its container's, in PVE.
/// Image settings → CIS settings: the values a benchmark leaves to the site (logon message,
/// the built-in accounts' new names, Linux banner and time servers). New bakes take them.
async fn get_cis_site(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: cis::CisSite = settings::load(&app.db, "cis_site").await?;
    Ok(Json(json!({ "site": s, "defaults": cis::CisSite::default() })))
}

async fn put_cis_site(State(app): State<AppState>, user: User, Json(s): Json<cis::CisSite>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if let Some(p) = s.problem() {
        return Err(ApiError::bad_request(p));
    }
    let trimmed = cis::CisSite {
        windows: cis::WinSite {
            legal_caption: s.windows.legal_caption.trim().into(),
            legal_text: s.windows.legal_text.trim().into(),
            admin_name: s.windows.admin_name.trim().into(),
            guest_name: s.windows.guest_name.trim().into(),
        },
        linux: cis::LinuxSite { banner: s.linux.banner.trim().into(), ntp: s.linux.ntp.split_whitespace().collect::<Vec<_>>().join(" ") },
    };
    settings::save(&app.db, "cis_site", &trimmed).await?;
    tracing::info!("CIS settings changed by {}", user.session.user);
    Ok(Json(trimmed))
}

async fn get_timezone(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    Ok(Json(selfnet::read_timezone(&app.pve).await?))
}

#[derive(Deserialize)]
struct ZoneChange {
    timezone: String,
}

/// Sets it and restarts the container. Refused while a job runs: the restart would cut it off.
async fn put_timezone(State(app): State<AppState>, user: User, Json(z): Json<ZoneChange>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if !selfnet::zone_ok(&z.timezone) {
        return Err(ApiError::bad_request(format!("'{}' is not a time zone", z.timezone)));
    }
    let running = app.jobs.running_ids().await.len();
    if running > 0 {
        return Err(ApiError::bad_request(format!("{running} job(s) running - the studio restarts to change its time zone; wait until they end")));
    }
    let tz = selfnet::set_timezone(&app.pve, &z.timezone).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    tracing::info!("time zone of container {} set to {} by {}, restarting", tz.vmid, tz.config, user.session.user);
    let (pve, node, vmid) = (app.pve.clone(), tz.node.clone(), tz.vmid);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Err(e) = selfnet::reboot(&pve, &node, vmid).await {
            tracing::warn!("restart of container {vmid} after the time zone change: {e:#}");
        }
    });
    Ok(Json(tz))
}

/// The CAs trusted for PVE's certificate: the cluster CA the installer configured, and the
/// ones added here.
async fn get_cas(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let cluster = app.pve.ca_file().map(cas::read_file).unwrap_or_default();
    Ok(Json(json!({ "cluster": cluster, "added": cas::read_file(&cas::path(&app.config.data_dir)) })))
}

#[derive(Deserialize)]
struct CaUpload {
    /// The file, base64.
    data: String,
    /// false: only say what the file holds.
    #[serde(default)]
    commit: bool,
}

async fn post_cas(State(app): State<AppState>, user: User, Json(u): Json<CaUpload>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(u.data.trim()).map_err(|_| ApiError::bad_request("the file did not arrive whole"))?;
    let parsed = cas::parse(&bytes).map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    if !u.commit {
        return Ok(Json(serde_json::to_value(&parsed).unwrap_or_default()));
    }
    if parsed.cas.is_empty() {
        return Err(ApiError::bad_request("the file holds no CA certificate"));
    }
    let names = parsed.cas.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ");
    let all = cas::add(&app.config.data_dir, parsed.cas)?;
    app.pve.set_extra_cas(&all.iter().map(|c| c.der.clone()).collect::<Vec<_>>())?;
    tracing::info!("trusted for PVE by {}: {names}", user.session.user);
    Ok(Json(json!({ "added": all })))
}

async fn delete_cas(State(app): State<AppState>, user: User, Path(fp): Path<String>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let all = cas::remove(&app.config.data_dir, &fp).map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    app.pve.set_extra_cas(&all.iter().map(|c| c.der.clone()).collect::<Vec<_>>())?;
    tracing::info!("no longer trusted for PVE, by {}: {fp}", user.session.user);
    Ok(Json(json!({ "added": all })))
}

/// The maintenance console (its own service, port and user): on, or switched off by a flag
/// file it reads - turned on again on the node with `pve-vm-studio console-enable`.
async fn get_console(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    // What runs, as systemd sees it (is-active needs no privileges); the password file can be
    // seen in its folder, though not read.
    let active = tokio::process::Command::new("systemctl").args(["is-active", "pve-vm-studio-console"]).output().await.ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned()).unwrap_or_default();
    Ok(Json(json!({
        "enabled": !crate::console::off_flag(&app.config.data_dir).exists(),
        "port": app.config.console_listen.port(),
        "installed": std::path::Path::new("/etc/systemd/system/pve-vm-studio-console.service").exists(),
        "active": active,
        "password_set": app.config.console_password_file().exists(),
    })))
}

#[derive(Deserialize)]
struct ConsoleSwitch {
    enabled: bool,
}

async fn put_console(State(app): State<AppState>, user: User, Json(c): Json<ConsoleSwitch>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let flag = crate::console::off_flag(&app.config.data_dir);
    if c.enabled {
        match tokio::fs::remove_file(&flag).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(ApiError::from(anyhow::anyhow!("switching the console on: {e}"))),
        }
    } else {
        tokio::fs::write(&flag, format!("switched off by {} at {}\n", user.session.user, chrono::Utc::now().to_rfc3339())).await.map_err(|e| ApiError::from(anyhow::anyhow!("switching the console off: {e}")))?;
    }
    tracing::info!("maintenance console switched {} by {}", if c.enabled { "on" } else { "off" }, user.session.user);
    Ok(StatusCode::NO_CONTENT)
}

/// The studio's own address, gateway and DNS servers - its container's, in PVE.
async fn get_network(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    Ok(Json(selfnet::read(&app.pve).await?))
}

/// Sets them and restarts the container. Refused while a job runs: the restart would cut it off.
async fn put_network(State(app): State<AppState>, user: User, Json(c): Json<selfnet::Change>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let running = app.jobs.running_ids().await.len();
    if running > 0 {
        return Err(ApiError::bad_request(format!("{running} job(s) running - the studio restarts to change its network; wait until they end")));
    }
    let server: ServerSettings = settings::load(&app.db, "server").await?;
    let own = selfnet::apply(&app.pve, &c, &server.fqdn).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    tracing::info!("network of container {} set by {} ({}), restarting", own.vmid, user.session.user, if own.mode == "dhcp" { "DHCP".to_owned() } else { own.ip.clone() });
    let (pve, node, vmid) = (app.pve.clone(), own.node.clone(), own.vmid);
    tokio::spawn(async move {
        // The answer goes out first; the reboot then takes the studio down with it.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Err(e) = selfnet::reboot(&pve, &node, vmid).await {
            tracing::warn!("restart of container {vmid} after the network change: {e:#}");
        }
    });
    Ok(Json(own))
}

async fn get_worker(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: media::WorkerSettings = settings::load(&app.db, "worker").await?;
    let mut v = serde_json::to_value(&s).unwrap_or_default();
    v["debug_tools"] = json!(app.config.debug_tools);
    v["downloads_bytes"] = json!(crate::dir_size(&app.config.data_dir.join("work").join("uup-files")).await);
    // The work volume, for "how many ISO builds fit".
    if let Some((total, free)) = media::volume(&app.config.data_dir.join("work")) {
        v["work_total"] = json!(total);
        v["work_free"] = json!(free);
        v["build_room"] = json!(media::BUILD_ROOM);
    }
    Ok(Json(v))
}

/// Empties the download cache (work/uup-files) now, instead of six idle hours later or never
/// while downloads are kept. Not while any job runs: a build may be reading from it.
async fn clear_downloads(State(app): State<AppState>, user: User) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if !app.jobs.idle().await {
        return Err(ApiError::bad_request("a job is running - it may be using the downloads; clear them once it has finished"));
    }
    let dir = app.config.data_dir.join("work").join("uup-files");
    let freed = crate::dir_size(&dir).await;
    match tokio::fs::remove_dir_all(&dir).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(ApiError::from(anyhow::anyhow!("clearing {}: {e}", dir.display()))),
    }
    tracing::info!("download cache cleared by {}: {:.1} GB", user.session.user, freed as f64 / 1e9);
    Ok(Json(json!({ "freed": freed })))
}

/// The media worker VM's memory and cores.
async fn put_worker(State(app): State<AppState>, user: User, Json(mut s): Json<media::WorkerSettings>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    // A debug tool: only with debug_tools in config.toml.
    s.keep_downloads &= app.config.debug_tools;
    if !(2048..=262_144).contains(&s.memory_mb) || !(1..=64).contains(&s.cores) {
        return Err(ApiError::bad_request("memory is 2048-262144 MiB, cores 1-64"));
    }
    if !(1..=4).contains(&s.parallel) {
        return Err(ApiError::bad_request("ISO builds at a time: 1-4"));
    }
    settings::save(&app.db, "worker", &s).await?;
    app.jobs.set_lane_limit("media", s.parallel as usize);
    Ok(StatusCode::NO_CONTENT)
}

async fn put_server(State(app): State<AppState>, user: User, Json(s): Json<ServerSettings>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let f = s.fqdn.trim().trim_end_matches('.').to_lowercase();
    if !f.is_empty() && !tls::valid_fqdn(&f) {
        return Err(ApiError::bad_request(format!("'{f}' is not a fully qualified DNS name")));
    }
    if !matches!(s.clock.as_str(), "" | "12h" | "24h") {
        return Err(ApiError::bad_request(format!("'{}' is not a time format - 12h or 24h", s.clock)));
    }
    settings::save(&app.db, "server", &ServerSettings { fqdn: f, clock: s.clock }).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_tls(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let paths = tls::Paths::new(&app.config.data_dir);
    let s: TlsSettings = settings::load(&app.db, "tls").await?;
    let info = tokio::fs::read(&paths.cert).await.ok().and_then(|c| tls::cert_info(&c).ok());
    let providers: Vec<serde_json::Value> = tls::dns_providers()
        .await
        .into_iter()
        .map(|id| {
            let saved = tls::has_credentials(&paths, &id);
            json!({ "id": id, "saved": saved })
        })
        .collect();
    Ok(Json(json!({
        "settings": s,
        "certificate": info,
        "providers": providers,
        "plain_http": app.config.plain_http,
        "http_listen": app.config.http_listen.map(|a| a.to_string()),
        "listen": app.config.listen.to_string(),
    })))
}

#[derive(Deserialize)]
struct AcmeRequest {
    #[serde(flatten)]
    acme: AcmeSettings,
    /// New credentials for the DNS provider; left out, the saved ones are used.
    credentials: Option<String>,
}

/// A Let's Encrypt certificate for the studio's name - also what a queued request runs
/// after a restart.
pub(crate) async fn certificate_job(app: AppState, log: crate::jobs::JobLog, fqdn: String, acme: AcmeSettings) -> anyhow::Result<()> {
    let paths = tls::Paths::new(&app.config.data_dir);
    let result = tls::acme_issue(&paths, app.tls.as_ref(), &fqdn, &acme, &log).await;
    let mut s: TlsSettings = settings::load(&app.db, "tls").await.unwrap_or_default();
    s.last_check = Some(chrono::Utc::now().to_rfc3339());
    s.last_error = result.as_ref().err().map(|e| format!("{e:#}"));
    if result.is_ok() {
        s.mode = "acme".into();
        s.acme = acme;
    }
    settings::save(&app.db, "tls", &s).await?;
    result.map(|_| ())
}

async fn provider_help(_user: User, Path(code): Path<String>) -> ApiResult<impl IntoResponse> {
    let help = tls::provider_help(&code).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(json!({ "help": help })))
}

async fn start_acme(State(app): State<AppState>, user: User, Json(req): Json<AcmeRequest>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if app.tls.is_none() {
        return Err(ApiError::bad_request("the studio runs with plain_http - it has no certificate to replace"));
    }
    let paths = tls::Paths::new(&app.config.data_dir);
    let mut acme = req.acme;
    let dns01 = acme.challenge == "dns-01";
    acme.extra_names = acme.extra_names.iter().map(|n| n.trim().trim_end_matches('.').to_lowercase()).filter(|n| !n.is_empty()).collect();
    if let Some(bad) = acme.extra_names.iter().find(|n| !tls::valid_cert_name(n, dns01)) {
        return Err(ApiError::bad_request(if bad.starts_with("*.") {
            format!("'{bad}': a wildcard needs the DNS-01 challenge")
        } else {
            format!("'{bad}' is not a DNS name")
        }));
    }
    if acme.challenge == "dns-01" {
        if let Some(c) = req.credentials.as_deref().filter(|c| !c.trim().is_empty()) {
            tls::save_credentials(&paths, &acme.dns_provider, c)
                .await
                .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
        } else if !tls::has_credentials(&paths, &acme.dns_provider) {
            return Err(ApiError::bad_request(format!("enter the credentials for {}", acme.dns_provider)));
        }
    } else if app.config.http_listen.is_none() {
        return Err(ApiError::bad_request("HTTP-01 needs the port-80 listener (http_listen in config.toml) - or use DNS-01"));
    }
    let server: ServerSettings = settings::load(&app.db, "server").await?;
    let a = app.clone();
    let job = app
        .jobs
        .spawn("certificate", "Let's Encrypt certificate", &user.session.user, json!({ "fqdn": server.fqdn, "extra": acme.extra_names, "acme": acme }), move |log| {
            certificate_job(a, log, server.fqdn, acme)
        })
        .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job }))))
}

#[derive(Deserialize)]
struct ImportRequest {
    cert: String,
    key: String,
}

async fn import_cert(State(app): State<AppState>, user: User, Json(req): Json<ImportRequest>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if app.tls.is_none() {
        return Err(ApiError::bad_request("the studio runs with plain_http - it has no certificate to replace"));
    }
    let paths = tls::Paths::new(&app.config.data_dir);
    let info = tls::install(&paths, app.tls.as_ref(), req.cert.as_bytes(), req.key.as_bytes())
        .await
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let mut s: TlsSettings = settings::load(&app.db, "tls").await?;
    s.mode = "imported".into();
    s.last_error = None;
    settings::save(&app.db, "tls", &s).await?;
    Ok(Json(info))
}

async fn new_self_signed(State(app): State<AppState>, user: User) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if app.tls.is_none() {
        return Err(ApiError::bad_request("the studio runs with plain_http - it has no certificate to replace"));
    }
    let server: ServerSettings = settings::load(&app.db, "server").await?;
    let (cert, key) = tls::self_signed(&tls::local_names(&server.fqdn))?;
    let paths = tls::Paths::new(&app.config.data_dir);
    let info = tls::install(&paths, app.tls.as_ref(), cert.as_bytes(), key.as_bytes()).await?;
    let mut s: TlsSettings = settings::load(&app.db, "tls").await?;
    s.mode = "self-signed".into();
    s.last_error = None;
    settings::save(&app.db, "tls", &s).await?;
    Ok(Json(info))
}

// ---- Windows: virtio-win ----

async fn get_windows(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: virtio::WindowsSettings = settings::load(&app.db, "windows").await?;
    let virtio::Upstream { releases, stable, latest } = virtio::upstream(&app.web, &app.db).await;
    // Which releases PVE already holds, on the bake node's ISO storage.
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let mut present = Vec::new();
    if let Ok(p) = bake.resolve(&app.pve).await {
        let storage = if s.iso_storage.is_empty() { p.iso_storage.clone() } else { s.iso_storage.clone() };
        if let Ok(vols) = app.pve.storage_content(&p.node, &storage, "iso").await {
            present = vols
                .iter()
                .filter_map(|v| v.volid.rsplit('/').next())
                .filter_map(|f| f.strip_prefix("virtio-win-")?.strip_suffix(".iso").map(str::to_owned))
                .collect();
        }
    }
    let mut pe: winpe::WinPe = settings::load(&app.db, "winpe").await?;
    // A WinPE deleted in PVE is not ready: the record goes with it (the bakes would boot nothing).
    if !pe.volid.is_empty()
        && let Some((storage, _)) = pe.volid.split_once(':')
        && let Ok(vols) = app.pve.storage_content(&pe.node, storage, "iso").await
        && !vols.iter().any(|v| v.volid == pe.volid)
    {
        pe = winpe::WinPe::default();
        settings::save(&app.db, "winpe", &pe).await?;
    }
    // Where WinPE stands against the newest build of the product it is built from.
    let newest = autoupdate::winpe_newest(&app).await;
    let vio_now = autoupdate::virtio_now(&app).await;
    let state = autoupdate::winpe_state(&pe, newest.as_ref().map(|n| (n.0.as_str(), n.1.as_str())), vio_now.as_deref());
    let winpe_newest = newest.map(|(build, uuid, release)| json!({ "build": build, "uuid": uuid, "release": release }));
    Ok(Json(json!({ "settings": s, "releases": releases, "stable": stable, "latest": latest, "present": present, "winpe": pe, "winpe_state": state, "winpe_newest": winpe_newest, "virtio_now": vio_now })))
}

async fn put_windows(State(app): State<AppState>, user: User, Json(s): Json<virtio::WindowsSettings>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    virtio::resolve(&s.virtio).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    if !winpe::UUP_PRODUCTS.contains(&s.winpe_from.as_str()) {
        return Err(ApiError::bad_request(format!("'{}' is not a product the studio builds WinPE from", s.winpe_from)));
    }
    settings::save(&app.db, "windows", &s).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The FoD ISO of each family and what is on it (read through the ISO mount, cached).
async fn get_fod(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: fod::FodSettings = settings::load(&app.db, "fod").await?;
    let mut media = serde_json::Map::new();
    for (family, volid) in [("server", &s.server), ("server2022", &s.server2022), ("server2019", &s.server2019), ("client", &s.client)] {
        if volid.is_empty() {
            continue;
        }
        let v = match iso_path(&app, volid) {
            // Deleted in PVE: missing - a deploy then takes the capabilities from Windows Update.
            Some(p) if !p.exists() => json!({ "ok": false, "missing": true, "error": "the ISO is not in PVE any more" }),
            Some(p) => match fod::inspect(&p, &app.config.data_dir.join("fod-cache.json")).await {
                Ok(m) => json!({ "ok": true, "media": m }),
                Err(e) => json!({ "ok": false, "error": format!("{e:#}") }),
            },
            None => json!({ "ok": false, "error": "not an ISO volume" }),
        };
        media.insert(family.into(), v);
    }
    Ok(Json(json!({ "settings": s, "media": media })))
}

#[derive(Deserialize)]
struct FodBuild {
    slot: String,
}

/// Builds a release's FoD ISO from Microsoft's update servers and sets it for that release.
async fn build_fod(State(app): State<AppState>, user: User, Json(q): Json<FodBuild>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let src = fod::source(&q.slot).ok_or_else(|| ApiError::bad_request("no such release"))?;
    already_running(&app, "fod", "fod", src.key).await?;
    let job = spawn_fod(&app, &user.session.user, src.key, false).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job }))))
}

/// Starts a release's FoD ISO build: the Media page's, and the maintenance window's check
/// (`check`: the ISO the studio built for the release is built again only when Microsoft's
/// newest build lists other packages).
pub async fn spawn_fod(app: &AppState, by: &str, key: &str, check: bool) -> ApiResult<String> {
    let src = fod::source(key).ok_or_else(|| ApiError::bad_request("no such release"))?;
    let title = format!("{} {} Features on Demand", if check { "Check" } else { "Build" }, src.name);
    let (a, key) = (app.clone(), src.key.to_owned());
    Ok(app.jobs.spawn("fod", &title, by, json!({ "fod": src.key, "check": check }), move |log| fod_job(a, log, key, check)).await?)
}

/// Builds a release's FoD ISO and sets it - also what a queued build runs after a restart.
pub(crate) async fn fod_job(app: AppState, log: crate::jobs::JobLog, key: String, check: bool) -> anyhow::Result<()> {
    let src = fod::source(&key).ok_or_else(|| anyhow::anyhow!("no FoD release {key}"))?;
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let win: virtio::WindowsSettings = settings::load(&app.db, "windows").await?;
    let p = bake.resolve(&app.pve).await?;
    let storage = if win.iso_storage.is_empty() { p.iso_storage.clone() } else { win.iso_storage.clone() };
    let mut s: fod::FodSettings = settings::load(&app.db, "fod").await?;
    let compare = if check {
        let have = s.slot_mut(src.key).map(|v| v.clone()).unwrap_or_default();
        match fod::studio_built(&have).then(|| iso_path(&app, &have)).flatten() {
            Some(path) => Some(path),
            None => {
                log.info(format!("{} has no Features on Demand ISO the studio built - nothing to check", src.name)).await;
                return Ok(());
            }
        }
    } else {
        None
    };
    let outcome = fod::build_uup(&app.pve, &log, &app.web, &app.config.data_dir.join("work"), &p.node, &storage, src, compare.as_deref()).await?;
    let uuid = match outcome {
        fod::Outcome::Built(built, uuid) => {
            if let Some(slot) = s.slot_mut(src.key) {
                *slot = built.volid.clone();
            }
            settings::save(&app.db, "fod", &s).await?;
            log.ok(format!("{} VMs use {} now ({} packages, {} satellites)", src.name, built.volid, built.packages, built.satellites)).await;
            // The job that made the slot's ISO - a check that built nothing sends no mail.
            let mut by: std::collections::HashMap<String, String> = settings::load(&app.db, "fod_built").await.unwrap_or_default();
            by.insert(src.key.to_owned(), log.id().to_owned());
            settings::save(&app.db, "fod_built", &by).await?;
            uuid
        }
        fod::Outcome::Unchanged(uuid) => uuid,
    };
    let mut checked: std::collections::HashMap<String, String> = settings::load(&app.db, "fod_checked").await.unwrap_or_default();
    checked.insert(src.key.to_owned(), uuid);
    settings::save(&app.db, "fod_checked", &checked).await?;
    Ok(())
}

async fn put_fod(State(app): State<AppState>, user: User, Json(s): Json<fod::FodSettings>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    for volid in [&s.server, &s.server2022, &s.server2019, &s.client].into_iter().filter(|v| !v.is_empty()) {
        let path = iso_path(&app, volid).ok_or_else(|| ApiError::bad_request(format!("{volid} is not an ISO volume")))?;
        fod::inspect(&path, &app.config.data_dir.join("fod-cache.json"))
            .await
            .map_err(|e| ApiError::bad_request(format!("{volid}: {e:#}")))?;
    }
    settings::save(&app.db, "fod", &s).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn fetch_virtio(State(app): State<AppState>, user: User) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let job = spawn_virtio(&app, &user.session.user).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job }))))
}

/// Downloads the virtio-win release the setting stands for into PVE: the Media page's, and
/// the automatic virtio-win update's.
pub async fn spawn_virtio(app: &AppState, by: &str) -> ApiResult<String> {
    let s: virtio::WindowsSettings = settings::load(&app.db, "windows").await?;
    let release_now = virtio::resolve(&s.virtio).await.unwrap_or_default();
    let a = app.clone();
    let job = app
        .jobs
        .spawn("virtio", "virtio-win drivers", by, json!({ "virtio": s.virtio, "release": release_now }), move |log| virtio_job(a, log))
        .await?;
    Ok(job)
}

/// virtio-win into PVE, the release the setting stands for when the job starts.
pub(crate) async fn virtio_job(app: AppState, log: crate::jobs::JobLog) -> anyhow::Result<()> {
    let s: virtio::WindowsSettings = settings::load(&app.db, "windows").await?;
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let p = bake.resolve(&app.pve).await?;
    let release = virtio::resolve(&s.virtio).await?;
    log.ok(format!("virtio-win {} resolves to {release}", s.virtio)).await;
    let storage = if s.iso_storage.is_empty() { p.iso_storage.clone() } else { s.iso_storage.clone() };
    let volid = virtio::fetch(&app.pve, &log, &p.node, &storage, &release).await?;
    // Following a channel, the releases it pointed at before are replaced: they go (a VM
    // that still has one attached keeps it). A pinned release leaves the others alone.
    if matches!(s.virtio.as_str(), "stable" | "latest") {
        for v in app.pve.storage_content(&p.node, &storage, "iso").await?.into_iter().filter(|v| v.volid != volid && virtio::is_ours(&v.volid)) {
            winpe::drop_replaced(&app.pve, &log, &v.volid, "virtio-win").await;
        }
    }
    Ok(())
}

// ---- Windows golds ----

/// Where the studio sees an ISO volume: <iso_root>/<storage>/<file>.
pub fn iso_path(app: &AppState, volid: &str) -> Option<std::path::PathBuf> {
    let (storage, rest) = volid.split_once(':')?;
    let file = rest.strip_prefix("iso/")?;
    if file.contains('/') || file.contains("..") || storage.contains('/') {
        return None;
    }
    Some(app.config.iso_root.join(storage).join(file))
}

/// Why an ISO PVE has is not readable here: the container's bind mount of that storage
/// holds a directory the host has deleted (link count 0) - a storage directory removed and
/// made again on the host leaves the mount on the old one until the container restarts.
fn iso_unreadable_why(iso_root: &std::path::Path, volid: &str) -> String {
    use std::os::unix::fs::MetadataExt;
    let storage = volid.split_once(':').map(|(s, _)| s).unwrap_or("");
    match std::fs::metadata(iso_root.join(storage)) {
        Ok(m) if m.nlink() == 0 => format!(
            " - the studio's mount of storage {storage} is stale (its directory was deleted and made again on the node); restart the studio's container to remount it"
        ),
        _ => String::new(),
    }
}

/// The ISO volumes on the bake node, and whether the studio can read each one.
async fn windows_isos(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let p = bake.resolve(&app.pve).await?;
    let res = app.pve.resources().await?;
    let pe: winpe::WinPe = settings::load(&app.db, "winpe").await?;
    let fod: fod::FodSettings = settings::load(&app.db, "fod").await?;
    let built: Vec<media::MediaIso> = settings::load(&app.db, "media_isos").await.unwrap_or_default();
    // The ISOs a gold with Keep current follows: they keep current whatever their own switch says.
    let followed: Vec<String> = autoupdate::tracks(&app).await.unwrap_or_default().into_iter().filter(|(_, golds)| !golds.is_empty()).map(|(i, _)| i.volid).collect();
    let mut out = Vec::new();
    for s in res.iter().filter(|r| r.kind == "storage" && r.node.as_deref() == Some(&p.node) && r.has_content("iso")) {
        let storage = s.storage.clone().unwrap_or_default();
        for v in app.pve.storage_content(&p.node, &storage, "iso").await.unwrap_or_default() {
            let file = v.volid.rsplit('/').next().unwrap_or("").to_owned();
            // The studio's own ISOs (seeds, WinPE) and the driver ISOs are not Windows media.
            if file.starts_with("pvs-") || file.starts_with("virtio-win") {
                continue;
            }
            let readable = iso_path(&app, &v.volid).is_some_and(|p| p.exists());
            // What it is: a WinPE or Features on Demand ISO the studio built (or uses as one)
            // is no Windows install media - nothing to bake a gold from.
            let kind = if file.starts_with("winpe-") || v.volid == pe.volid {
                "winpe"
            } else if file.starts_with("fod-") || [&fod.server, &fod.server2022, &fod.server2019, &fod.client].contains(&&v.volid) {
                "fod"
            } else {
                "windows"
            };
            // Keep current is for an ISO the studio built from a product with a build line
            // of its own: null for every other.
            let keep = built.iter().find(|m| m.volid == v.volid).filter(|m| uup::product(&m.product).is_some_and(|p| p.listed)).map(|m| m.keep_current);
            out.push(json!({ "volid": v.volid, "file": file, "size": v.size, "storage": storage, "readable": readable, "kind": kind, "keep_current": keep, "keep_by_gold": followed.contains(&v.volid) }));
        }
    }
    Ok(Json(json!({ "node": p.node, "isos": out, "iso_root": app.config.iso_root })))
}

/// An ISO of the Media list as a download, read through the studio's mount. Never one of
/// the studio's seeds (pvs-): they carry a VM's passwords.
// shortcut: no Range support, so a broken download starts over; add it when resume matters.
async fn download_windows_iso(State(app): State<AppState>, user: User, axum::extract::Query(q): axum::extract::Query<IsoQuery>) -> ApiResult<impl IntoResponse> {
    let path = iso_path(&app, &q.volid).ok_or_else(|| ApiError::bad_request("not an ISO volume"))?;
    let file = path.file_name().and_then(|f| f.to_str()).unwrap_or_default().replace('"', "");
    if !file.ends_with(".iso") || file.starts_with("pvs-") {
        return Err(ApiError::bad_request("not an ISO the studio hands out"));
    }
    user.require(&app, &format!("/storage/{}", q.volid.split(':').next().unwrap_or_default()), "Datastore.Audit").await?;
    let f = tokio::fs::File::open(&path).await.map_err(|_| ApiError::not_found(format!("the studio cannot read {}", q.volid)))?;
    let len = f.metadata().await.map(|m| m.len()).unwrap_or(0);
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::with_capacity(f, 1 << 20));
    tracing::info!("{} downloads ISO {}", user.session.user, q.volid);
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (axum::http::header::CONTENT_LENGTH, len.to_string()),
            (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"{file}\"")),
        ],
        body,
    ))
}

#[derive(Deserialize)]
struct IsoQuery {
    volid: String,
}

/// Deletes an ISO from PVE - not the WinPE every bake boots, not one a running job reads.
/// A Features on Demand slot that pointed at it is emptied; golds baked from it stay.
async fn delete_windows_iso(State(app): State<AppState>, user: User, axum::extract::Query(q): axum::extract::Query<IsoQuery>) -> ApiResult<impl IntoResponse> {
    let Some((storage, file)) = q.volid.split_once(':').filter(|(_, f)| f.starts_with("iso/") && f.ends_with(".iso")) else {
        return Err(ApiError::bad_request("not an ISO volume"));
    };
    user.require(&app, &format!("/storage/{storage}"), "Datastore.Allocate").await?;
    let pe: winpe::WinPe = settings::load(&app.db, "winpe").await?;
    if pe.volid == q.volid {
        return Err(ApiError::bad_request(format!("{} is the WinPE every Windows bake boots - build another WinPE first", file.trim_start_matches("iso/"))));
    }
    let running: Vec<(String, String)> = sqlx::query_as("SELECT title, params FROM jobs WHERE status = 'running'").fetch_all(&app.db).await?;
    if let Some((title, _)) = running.iter().find(|(_, p)| p.contains(&q.volid)) {
        return Err(ApiError::new(StatusCode::CONFLICT, format!("{title} is running and reads it - wait for it, or abort it")));
    }
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let p = bake.resolve(&app.pve).await?;
    app.pve.delete_volume(&p.node, &q.volid).await?;
    let mut fod: fod::FodSettings = settings::load(&app.db, "fod").await?;
    let mut emptied = false;
    for slot in [&mut fod.server, &mut fod.server2022, &mut fod.server2019, &mut fod.client] {
        if *slot == q.volid {
            slot.clear();
            emptied = true;
        }
    }
    if emptied {
        settings::save(&app.db, "fod", &fod).await?;
    }
    tracing::info!("{} deleted ISO {}", user.session.user, q.volid);
    Ok(StatusCode::NO_CONTENT)
}

// The CIS benchmark the studio has for a Windows gold id, for the bake form's Hardening row,
// with the baked-in policies each level contradicts (the form turns them off), the ones it
// turns on (on and greyed out), and the rules a policy makes exceptions of.
fn win_cis_json(image_id: &str, i: &wim::WimImage) -> serde_json::Value {
    let (client, core) = (i.installation_type == "Client", i.installation_type == "Server Core");
    cis::win_benchmark_for(image_id).map_or(serde_json::Value::Null, |b| {
        let off = |level| windows::cis_conflicting_features(client, core, b, level).into_iter().map(|(f, rules)| json!({ "id": f, "rules": rules })).collect::<Vec<_>>();
        let forced = |level| windows::cis_forced_features(b, level).into_iter().map(|(f, why)| json!({ "id": f, "why": why })).collect::<Vec<_>>();
        let excepts = |level| {
            windows::WIN_FEATURES
                .iter()
                .filter_map(|f| {
                    let e = windows::cis_feature_exceptions(&[f.id.to_owned()], b, level);
                    (!e.is_empty()).then(|| json!({ "id": f.id, "rules": e.iter().map(|x| x.id.clone()).collect::<Vec<_>>(), "reason": e[0].reason }))
                })
                .collect::<Vec<_>>()
        };
        json!({ "name": b.name, "version": b.version, "dir": b.dir,
            "conflicts": { "1": off(1), "2": off(2) }, "forced": { "1": forced(1), "2": forced(2) }, "excepts": { "1": excepts(1), "2": excepts(2) } })
    })
}

async fn windows_images(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<IsoQuery>) -> ApiResult<impl IntoResponse> {
    let path = iso_path(&app, &q.volid).ok_or_else(|| ApiError::bad_request("not an ISO volume"))?;
    if !path.exists() {
        return Err(ApiError::bad_request(format!(
            "the studio cannot read {} - its ISO storage is not mounted into the container at {}",
            q.volid,
            app.config.iso_root.display()
        )));
    }
    let images = wim::inspect(&path, &app.config.data_dir.join("wim-cache.json"))
        .await
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let out: Vec<serde_json::Value> = images
        .iter()
        .map(|i| {
            json!({
                "index": i.index, "name": i.name, "edition_id": i.edition_id,
                "installation_type": i.installation_type, "language": i.language, "build": i.build, "version": i.version,
                "size_gb": (i.total_bytes as f64 / (1u64 << 30) as f64 * 10.0).round() / 10.0,
                "image_id": windows::image_id(i),
                "cis": win_cis_json(&windows::image_id(i), i),
                // The virtual editions this index can be baked as, with the gold id each gives.
                // ...unless the ISO holds that edition as an image of its own: then that index
                // is the honest way to it, and the upgrade would only bake the same gold twice.
                "virtual": windows::VIRTUAL_EDITIONS.iter().filter(|v| windows::virtual_edition_fits(v.key, i) && !windows::virtual_on_media(v.key, &images))
                    .map(|v| json!({ "key": v.key, "label": v.display, "image_id": windows::gold_image_id(i, v.key), "cis": win_cis_json(&windows::gold_image_id(i, v.key), i) })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(Json(json!({
        "images": out,
        "timezones": windows::TIME_ZONES.iter().map(|(w, i)| json!({ "id": w, "iana": i })).collect::<Vec<_>>(),
        // The container runs in the node's time zone (installed with --timezone host).
        "default_timezone": windows::windows_tz_for(
            std::fs::read_to_string("/etc/timezone").unwrap_or_default().trim()
        ),
        "features": windows::WIN_FEATURES.iter().map(|f| json!({ "id": f.id, "label": f.label, "scope": f.scope, "tip": f.tip })).collect::<Vec<_>>(),
    })))
}

async fn start_windows_bake(
    State(app): State<AppState>,
    user: User,
    Json(opt): Json<windows::WinBakeOptions>,
) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let (job, gold_id) = spawn_windows_bake(&app, &user.session.user, opt, json!({})).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job, "gold": gold_id }))))
}

/// Starts a Windows bake: the form's, and the auto-update's (`extra` goes into the job's
/// params). Returns (job, gold).
/// A Windows bake's checks and its gold record ("baking"): the image on the ISO, the
/// policies, WinPE. Returns (gold, image, ISO path) - the bake form's, the window's.
pub async fn prepare_windows_bake(app: &AppState, opt: &mut windows::WinBakeOptions) -> ApiResult<(String, wim::WimImage, std::path::PathBuf)> {
    opt.upgrade();
    let path = iso_path(app, &opt.iso).ok_or_else(|| ApiError::bad_request("not an ISO volume"))?;
    let images = wim::inspect(&path, &app.config.data_dir.join("wim-cache.json"))
        .await
        .map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    let img = images
        .into_iter()
        .find(|i| i.index == opt.index)
        .ok_or_else(|| ApiError::bad_request(format!("{} has no image {}", opt.iso, opt.index)))?;
    if let Some(bad) = opt.features.iter().find(|f| !windows::WIN_FEATURES.iter().any(|w| w.id == f.as_str())) {
        return Err(ApiError::bad_request(format!("unknown policy {bad}")));
    }
    let pe: winpe::WinPe = settings::load(&app.db, "winpe").await?;
    if pe.volid.is_empty() {
        return Err(ApiError::bad_request("no WinPE yet - build it under Settings → Windows first"));
    }
    let gold_id = golds::new_build_id(&app.db, &app.pve).await?;
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    if !opt.edition_upgrade.is_empty() {
        let v = windows::virtual_edition(&opt.edition_upgrade)
            .ok_or_else(|| ApiError::bad_request(format!("unknown virtual edition {}", opt.edition_upgrade)))?;
        if !windows::virtual_edition_fits(v.key, &img) {
            return Err(ApiError::bad_request(format!("{} cannot become {}. {}", img.name, v.display, v.hint)));
        }
    }
    let image_id = windows::gold_image_id(&img, &opt.edition_upgrade);
    // Hotpatch is Windows Server 2025's: on any other image the policy is not baked.
    opt.features.retain(|f| f != "hotpatch" || image_id.starts_with("ws2025-"));
    if let Some(c) = &mut opt.cis
        && c.level > 0
    {
        if c.level > 2 {
            return Err(ApiError::bad_request("CIS is Level 1 or Level 2"));
        }
        let Some(b) = cis::win_benchmark_for(&image_id) else {
            return Err(ApiError::bad_request(format!("the studio has no CIS benchmark for {image_id}")));
        };
        // The level's own policies (Prefer IPv4 for the IPv6 rule it keeps as an exception),
        // and the exceptions a chosen policy brings (Remote Desktop over W11 Level 2).
        for (f, _) in windows::cis_forced_features(b, c.level) {
            if !opt.features.iter().any(|x| x == f) {
                opt.features.push(f.to_owned());
            }
        }
        for e in windows::cis_feature_exceptions(&opt.features, b, c.level) {
            if !c.exceptions.iter().any(|x| x.id == e.id) {
                c.exceptions.push(e);
            }
        }
        // The site's values as they are now - a rebake takes today's, not the old gold's.
        c.site = settings::load(&app.db, "cis_site").await?;
        // CIS wins over a baked-in policy that contradicts it at this level.
        let clash: Vec<String> = windows::cis_conflicting_features(img.installation_type == "Client", img.installation_type == "Server Core", b, c.level)
            .into_iter()
            .filter(|(f, _)| opt.features.iter().any(|x| x == f))
            .map(|(f, rules)| format!("{} ({})", windows::WIN_FEATURES.iter().find(|w| w.id == f).map_or(f, |w| w.label), rules.join("; ")))
            .collect();
        if !clash.is_empty() {
            return Err(ApiError::bad_request(format!("CIS Level {} contradicts these baked-in policies - leave them out: {}", c.level, clash.join(", "))));
        }
        let id_ok = |id: &str| !id.is_empty() && id.len() <= 16 && id.chars().all(|ch| ch.is_ascii_digit() || ch == '.');
        if let Some(e) = c.exceptions.iter().find(|e| !id_ok(&e.id) || e.reason.trim().is_empty() || e.reason.len() > 300) {
            return Err(ApiError::bad_request(format!("CIS exception '{}': a recommendation number and a reason", e.id)));
        }
    }
    sqlx::query(
        "INSERT INTO golds (id, image_id, os, name, node, storage, status, options, created_at) \
         VALUES (?, ?, 'windows', ?, '', '', 'baking', ?, ?)",
    )
    .bind(&gold_id)
    .bind(&image_id)
    .bind(golds::working_name(&gold_id))
    .bind(serde_json::to_string(&opt).unwrap_or_default())
    .bind(&now)
    .execute(&app.db)
    .await?;

    Ok((gold_id, img, path))
}

pub async fn spawn_windows_bake(app: &AppState, by: &str, mut opt: windows::WinBakeOptions, extra: serde_json::Value) -> ApiResult<(String, String)> {
    let (gold_id, img, path) = prepare_windows_bake(app, &mut opt).await?;
    let gid = gold_id.clone();
    let image_id = windows::gold_image_id(&img, &opt.edition_upgrade);
    let title = format!("Bake {}", names::gold_from(&image_id, if img.version.is_empty() { &img.build } else { &img.version }, &opt.iso, &gold_id, false, &img.name));
    let mut params = json!({ "gold": gold_id, "iso": opt.iso, "index": opt.index });
    if let (Some(p), Some(e)) = (params.as_object_mut(), extra.as_object()) {
        p.extend(e.clone());
    }
    let a = app.clone();
    let job = app.jobs.spawn("bake", &title, by, params, move |log| windows_bake_job(a, log, gid, opt, img, path)).await?;
    sqlx::query("UPDATE golds SET job_id = ? WHERE id = ?").bind(&job).bind(&gold_id).execute(&app.db).await?;
    Ok((job, gold_id))
}

/// A Windows bake's work, settings read when it starts - also what a queued bake runs
/// after a restart.
pub(crate) async fn windows_bake_job(app: AppState, log: crate::jobs::JobLog, gid: String, opt: windows::WinBakeOptions, img: wim::WimImage, path: std::path::PathBuf) -> anyhow::Result<()> {
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let win: virtio::WindowsSettings = settings::load(&app.db, "windows").await?;
    let pe: winpe::WinPe = settings::load(&app.db, "winpe").await?;
    let (pve, db, work) = (app.pve.clone(), app.db.clone(), app.config.data_dir.join("work"));
    let sha_cache = app.config.data_dir.join("iso-sha256-cache.json");
    let result = async {
        let p = bake.resolve(&pve).await?.with_disk_storage(&pve, opt.disk_storage.as_deref()).await?;
        sqlx::query("UPDATE golds SET node = ?, storage = ? WHERE id = ?")
            .bind(&p.node)
            .bind(&p.disk_storage)
            .bind(&gid)
            .execute(&db)
            .await?;
        log.info(format!(
            "Baking {} (index {} of {}) on {}: disk on {}",
            img.name, img.index, opt.iso, p.node, p.disk_storage
        ))
        .await;
        log.run(format!("Hashing {} (SHA-256)", opt.iso)).await;
        let clock = std::time::Instant::now();
        let iso_sha256 = golds::iso_sha256(&path, &sha_cache).await?;
        log.ok(format!("SHA-256 {iso_sha256} ({}s)", clock.elapsed().as_secs())).await;
        let release = virtio::resolve(&win.virtio).await?;
        let iso_storage = if win.iso_storage.is_empty() { p.iso_storage.clone() } else { win.iso_storage.clone() };
        let virtio_volid = virtio::fetch(&pve, &log, &p.node, &iso_storage, &release).await?;
        if pe.node != p.node {
            anyhow::bail!("the WinPE was built on {}, the bake runs on {} - rebuild it there under Settings", pe.node, p.node);
        }
        // A Windows Insider gold has no guest agent: its VMs are for a look at a preview.
        let isos: Vec<crate::media::MediaIso> = settings::load(&app.db, "media_isos").await.unwrap_or_default();
        let product = isos.iter().find(|i| i.volid == opt.iso).and_then(|i| crate::uup::product(&i.product));
        let agent = !windows::insider_image(&img, product);
        if !agent {
            log.info("Windows Insider build: no guest agent - its VMs deploy through the WinPE deploy pass and are not followed once they start").await;
        }
        windows::bake(
            windows::WinBake { pve: &pve, db: &db, log: &log, work: &work },
            &gid,
            &p,
            &img,
            &opt,
            &pe.volid,
            &virtio_volid,
            &release,
            &iso_sha256,
            agent,
        )
        .await
    }
    .await;
    if result.is_err() {
        let _ = sqlx::query("UPDATE golds SET status = 'failed' WHERE id = ? AND status = 'baking'")
            .bind(&gid)
            .execute(&db)
            .await;
    }
    result
}

// ---- WinPE ----

async fn get_winpe(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let pe: winpe::WinPe = settings::load(&app.db, "winpe").await?;
    Ok(Json(pe))
}

async fn build_winpe(State(app): State<AppState>, user: User, Json(q): Json<IsoQuery>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let path = iso_path(&app, &q.volid).ok_or_else(|| ApiError::bad_request("not an ISO volume"))?;
    if !path.exists() {
        return Err(ApiError::bad_request(format!("the studio cannot read {}", q.volid)));
    }
    let (a, volid) = (app.clone(), q.volid.clone());
    let job = app
        .jobs
        .spawn("winpe", "Build WinPE", &user.session.user, json!({ "iso": q.volid }), move |log| winpe_iso_job(a, log, volid))
        .await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job }))))
}

/// The virtio-win ISO WinPE carries its vioscsi from, fetched into PVE and readable here.
async fn winpe_virtio(app: &AppState, log: &crate::jobs::JobLog, node: &str, storage: &str) -> anyhow::Result<(String, std::path::PathBuf)> {
    let win: virtio::WindowsSettings = settings::load(&app.db, "windows").await?;
    let release = virtio::resolve(&win.virtio).await?;
    let vio_volid = virtio::fetch(&app.pve, log, node, storage, &release).await?;
    let vio_path = app.config.iso_root.join(storage).join(virtio::iso_name(&release));
    // vioscsi is not optional: every pass reaches its virtio-scsi disk through it.
    if !vio_path.exists() {
        anyhow::bail!("{vio_volid} is not readable through the studio's ISO mount, and WinPE is never built without vioscsi{}", iso_unreadable_why(&app.config.iso_root, &vio_volid));
    }
    Ok((release, vio_path))
}

/// Where WinPE is built: the bake node and the Windows ISO storage.
async fn winpe_place(app: &AppState) -> anyhow::Result<(String, String)> {
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let win: virtio::WindowsSettings = settings::load(&app.db, "windows").await?;
    let p = bake.resolve(&app.pve).await?;
    let storage = if win.iso_storage.is_empty() { p.iso_storage.clone() } else { win.iso_storage.clone() };
    Ok((p.node, storage))
}

/// WinPE from a Windows ISO - also what a queued build runs after a restart.
pub(crate) async fn winpe_iso_job(app: AppState, log: crate::jobs::JobLog, volid: String) -> anyhow::Result<()> {
    let path = iso_path(&app, &volid).ok_or_else(|| anyhow::anyhow!("{volid} is not an ISO volume"))?;
    let (node, storage) = winpe_place(&app).await?;
    let (release, vio_path) = winpe_virtio(&app, &log, &node, &storage).await?;
    let work = app.config.data_dir.join("work");
    winpe::build(&app.pve, &app.db, &log, &work, &volid, &path, &node, &storage, Some((release.as_str(), vio_path.as_path()))).await.map(|_| ())
}

/// WinPE from Microsoft's files (a UUP set) - also what a queued build runs after a restart.
pub(crate) async fn winpe_uup_job(app: AppState, log: crate::jobs::JobLog, uuid: String, lang: String) -> anyhow::Result<()> {
    let (node, storage) = winpe_place(&app).await?;
    let (release, vio_path) = winpe_virtio(&app, &log, &node, &storage).await?;
    let work = app.config.data_dir.join("work");
    winpe::build_uup(&app.pve, &app.db, &log, &app.web, &work, &uuid, &lang, &node, &storage, Some((release.as_str(), vio_path.as_path()))).await.map(|_| ())
}

#[derive(Deserialize)]
struct UupProduct {
    #[serde(default)]
    product: String,
}

/// The full builds of a product in the UUP dump catalog, newest first.
async fn uup_builds(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<UupProduct>) -> ApiResult<impl IntoResponse> {
    // WinPE comes from Windows Server vNext or Windows Server 2025 (WindowsSettings.winpe_from).
    let p = winpe::UUP_PRODUCTS
        .iter()
        .filter_map(|id| uup::product(id))
        .find(|p| q.product.is_empty() || q.product == p.id || q.product == p.name)
        .ok_or_else(|| ApiError::bad_request(format!("'{}' is not a product the studio builds WinPE from", q.product)))?;
    let product = p.name;
    let builds: Vec<_> = uup::product_builds(&app.web, p, false)
        .await?
        .into_iter()
        .take(12)
        .map(|b| {
            let release = uup::release_kind(p, &b.build, b.created);
            let mut v = serde_json::to_value(&b).unwrap_or_default();
            v["release"] = json!(release);
            v
        })
        .collect();
    Ok(Json(json!({ "product": product, "builds": builds })))
}

#[derive(Deserialize)]
struct UupId {
    id: String,
}

async fn uup_languages(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<UupId>) -> ApiResult<impl IntoResponse> {
    let langs = uup::languages(&app.web, &q.id).await?;
    Ok(Json(langs))
}

#[derive(Deserialize)]
struct UupWinPe {
    uuid: String,
    lang: String,
    #[serde(default)]
    build: String,
}

/// WinPE from Microsoft's own files - no Windows ISO needed.
async fn build_winpe_uup(State(app): State<AppState>, user: User, Json(q): Json<UupWinPe>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let job = spawn_winpe_uup(&app, &user.session.user, &q.uuid, &q.lang, &q.build).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job }))))
}

/// Starts a WinPE build from a UUP set: the Media page's, and the automatic WinPE update's.
pub async fn spawn_winpe_uup(app: &AppState, by: &str, uuid: &str, lang: &str, build: &str) -> ApiResult<String> {
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !ok(uuid) || !ok(lang) {
        return Err(ApiError::bad_request("not a UUP build id and language"));
    }
    already_running(app, "winpe", "uup", uuid).await?;
    let (a, uuid, lang, build) = (app.clone(), uuid.to_owned(), lang.to_owned(), build.to_owned());
    let title = if build.is_empty() { "Build WinPE from Microsoft".to_owned() } else { format!("Build WinPE {} from Microsoft", build) };
    let job = app
        .jobs
        .spawn("winpe", &title, by, json!({ "uup": uuid, "lang": lang, "build": build }), move |log| winpe_uup_job(a, log, uuid, lang))
        .await?;
    Ok(job)
}

// ---- resource pools ----

/// PVE's resource pools, for the VM card's Pool picker - every pool, also the empty ones.
async fn list_pools(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let pools: Vec<serde_json::Value> = app.pve.get("/pools").await?;
    let mut out: Vec<serde_json::Value> = pools
        .into_iter()
        .map(|p| json!({ "id": p["poolid"], "comment": p["comment"].as_str().unwrap_or("") }))
        .collect();
    out.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(Json(out))
}

#[derive(Deserialize)]
struct WingetQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    id: String,
}

/// WinGet's catalog for the VM card's Applications picker: packages matching `q`.
async fn winget_search(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<WingetQuery>) -> ApiResult<impl IntoResponse> {
    Ok(Json(crate::winget::search(&app.web, &app.config.data_dir, &q.q).await?))
}

/// One package's newest manifest: publisher, licence, and whether it installs machine-wide.
async fn winget_package(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<WingetQuery>) -> ApiResult<impl IntoResponse> {
    Ok(Json(crate::winget::package(&app.web, &app.config.data_dir, q.id.trim()).await?))
}

#[derive(Deserialize)]
struct NotifyQuery {
    #[serde(default)]
    limit: Option<i64>,
}

/// What happened lately, newest first - the topbar's bell.
async fn list_notifications(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<NotifyQuery>) -> ApiResult<impl IntoResponse> {
    Ok(Json(crate::notify::list(&app, q.limit.unwrap_or(30)).await?))
}

/// The datacenter's tag colours, for the Deployment plan's tags. Empty when the token may
/// not read the cluster options - the tags then show PVE's default colours.
async fn list_tag_colours(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    Ok(Json(json!({ "colours": crate::tags::colours(&app.pve).await.unwrap_or_default() })))
}

#[derive(Deserialize)]
struct NewPool {
    name: String,
    #[serde(default)]
    comment: String,
}

/// Creates a pool now, so the picker can select it (PVE's own rule: Pool.Allocate).
async fn create_pool(State(app): State<AppState>, user: User, Json(q): Json<NewPool>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/pool", "Pool.Allocate").await?;
    let name = q.name.trim();
    let ok = !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !ok {
        return Err(ApiError::bad_request("a pool name is letters, digits, '-', '_' and '.' - up to 64"));
    }
    app.pve.ensure_pool(name, q.comment.trim()).await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": name }))))
}

// ---- Windows media (UUP) ----

#[derive(Deserialize)]
struct MediaQuery {
    #[serde(default)]
    product: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    lang: String,
    #[serde(default)]
    editions: String,
    #[serde(default)]
    fresh: bool,
}

/// Every product with its newest build, from one reading of the catalog.
async fn media_products(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<MediaQuery>) -> ApiResult<impl IntoResponse> {
    // Refresh asks the Insider channels again too - in the background, at most every quarter
    // of an hour; the page shows the last answers meanwhile.
    if q.fresh && uup::offers_age().is_none_or(|a| a >= 900) {
        let (web, db) = (app.web.clone(), app.db.clone());
        tokio::spawn(async move {
            if let Err(e) = uup::refresh_offers(&web, &db, false).await {
                tracing::warn!("Insider channels not asked: {e:#}");
            }
        });
    }
    let mut out = Vec::new();
    for p in uup::PRODUCTS.iter().filter(|p| p.listed) {
        let builds = uup::product_builds(&app.web, p, q.fresh).await?;
        // A channel that has not answered yet: asking (the page looks again), or why not.
        let (asking, error) = match p.ring {
            Some(_) if uup::offer(p).is_none() => {
                let e = uup::offer_error(p);
                (e.is_none(), e)
            }
            Some(_) => (false, uup::offer_error(p)),
            None => (false, None),
        };
        let newest = builds.first().map(|b| json!({ "build": b.build, "created": b.created, "kind": uup::release_kind(p, &b.build, b.created) }));
        out.push(json!({ "id": p.id, "name": p.name, "group": p.group, "kind": p.kind, "insider": p.insider, "support": p.support, "count": builds.len(), "newest": newest, "error": error, "asking": asking }));
    }
    Ok(Json(json!({ "products": out, "checked": uup::catalog_age().await })))
}

/// A product's builds, newest first - every one of them can be built.
async fn media_builds(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<MediaQuery>) -> ApiResult<impl IntoResponse> {
    let p = uup::product(&q.product).ok_or_else(|| ApiError::bad_request("no such product"))?;
    let builds = uup::product_builds(&app.web, p, q.fresh).await?;
    let built = live_media_isos(&app).await;
    let out: Vec<serde_json::Value> = builds
        .iter()
        .take(60)
        .map(|b| {
            let isos: Vec<&media::MediaIso> = built.iter().filter(|m| m.uuid == b.uuid || (uup::product(&m.product).is_some_and(|mp| mp.id == p.id) && m.build == b.build)).collect();
            json!({ "uuid": b.uuid, "build": b.build, "title": b.title, "created": b.created, "kind": uup::release_kind(p, &b.build, b.created), "isos": isos })
        })
        .collect();
    // Microsoft Update's answer for this product: until its first sync, the labels are dates.
    let wu = match crate::wu::category(p.id) {
        Some(c) => json!({ "checked": crate::wu::checked(c), "syncing": crate::wu::syncing() }),
        None => json!({ "checked": true, "syncing": false }),
    };
    Ok(Json(json!({ "product": p.id, "builds": out, "wu": wu })))
}

/// A build's languages and, in one of them, its editions with Microsoft's names.
async fn media_editions(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<MediaQuery>) -> ApiResult<impl IntoResponse> {
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !ok(&q.id) {
        return Err(ApiError::bad_request("not a UUP build id"));
    }
    let langs = uup::languages(&app.web, &q.id).await?;
    let lang = if ok(&q.lang) && langs.contains(&q.lang) { q.lang.clone() } else if langs.iter().any(|l| l == "en-us") { "en-us".into() } else { langs.first().cloned().unwrap_or_default() };
    let mut editions = if lang.is_empty() { vec![] } else { uup::editions_named(&app.web, &q.id, &lang).await? };
    // Azure Edition (SERVERTURBINE) is a bake choice - an edition upgrade of Datacenter - not media.
    editions.retain(|(code, _)| !code.to_uppercase().starts_with("SERVERTURBINE"));
    Ok(Json(json!({ "langs": langs, "lang": lang,
        "editions": editions.into_iter().map(|(code, name)| json!({ "code": code, "name": name })).collect::<Vec<_>>() })))
}

/// What a build downloads, before it starts: the edition images, the updates, the rest.
async fn media_size(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<MediaQuery>) -> ApiResult<impl IntoResponse> {
    let p = uup::product(&q.product).ok_or_else(|| ApiError::bad_request("no such product"))?;
    let editions: Vec<String> = q.editions.split(',').filter(|e| !e.is_empty()).map(str::to_owned).collect();
    if editions.is_empty() {
        return Ok(Json(json!({ "total": 0, "updates": 0, "files": 0 })));
    }
    let mut files: Vec<uup::File> = Vec::new();
    for e in &editions {
        for f in uup::files_cached(&app.web, &app.config.data_dir.join("uup-files-cache.json"), &q.id, &q.lang, e).await? {
            if media::wanted(p.kind, &f, &editions, &q.lang) && !media::deferrable(p.kind, &f.name) && !files.iter().any(|x| x.name == f.name) {
                files.push(f);
            }
        }
    }
    let updates: u64 = files.iter().filter(|f| media::is_update(&f.name)).map(|f| f.size).sum();
    let total: u64 = files.iter().map(|f| f.size).sum();
    let free = std::process::Command::new("df").args(["-B1", "--output=avail"]).arg(app.config.data_dir.join("work")).output().ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().nth(1).and_then(|l| l.trim().parse::<u64>().ok()));
    Ok(Json(json!({ "total": total, "updates": updates, "files": files.len(), "free": free,
        "worker": files.iter().any(|f| media::is_update(&f.name)) })))
}

#[derive(Deserialize)]
pub struct MediaBuild {
    pub product: String,
    pub uuid: String,
    pub build: String,
    pub lang: String,
    pub editions: Vec<String>,
}

async fn media_build(State(app): State<AppState>, user: User, Json(q): Json<MediaBuild>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let job = spawn_media_build(&app, &user.session.user, q, json!({})).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": job }))))
}

/// How a worker VM reaches the studio: this very server, its key pinned.
async fn worker_link(app: &AppState) -> ApiResult<media::Link> {
    let port = app.config.listen.port();
    Ok(if app.config.plain_http {
        media::Link { base: format!("http://{{ip}}:{port}"), pin: String::new() }
    } else {
        let cert = tokio::fs::read(tls::Paths::new(&app.config.data_dir).cert).await.map_err(|e| ApiError::from(anyhow::anyhow!("reading the studio's certificate: {e}")))?;
        let pin = media::cert_pin(&cert).ok_or_else(|| ApiError::from(anyhow::anyhow!("could not read the studio's certificate key")))?;
        media::Link { base: format!("https://{{ip}}:{port}"), pin }
    })
}

/// Starts a Windows media build: the blade's, and the auto-update's (`extra` goes into
/// the job's params).
pub async fn spawn_media_build(app: &AppState, by: &str, q: MediaBuild, extra: serde_json::Value) -> ApiResult<String> {
    let p = uup::product(&q.product).ok_or_else(|| ApiError::bad_request("no such product"))?;
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
    if !ok(&q.uuid) || !ok(&q.lang) || !ok(&q.build) || q.editions.is_empty() || !q.editions.iter().all(|e| ok(e) && !e.to_uppercase().starts_with("SERVERTURBINE")) {
        return Err(ApiError::bad_request("pick a build, a language and at least one edition"));
    }
    already_running(app, "media", "uuid", &q.uuid).await?;
    worker_link(app).await?;
    let title = format!("Build {} {} media ({})", p.name, q.build, uup::lang_tag(&q.lang));
    // The run's work folder: a new one, or the interrupted run's when it is continued.
    let run = extra["run"].as_str().filter(|r| r.starts_with("run-") && r[4..].chars().all(|c| c.is_ascii_hexdigit())).map(str::to_owned)
        .unwrap_or_else(|| format!("run-{}", uuid::Uuid::new_v4().simple()));
    let mut params = json!({ "media": p.id, "build": q.build, "uuid": q.uuid, "lang": q.lang, "editions": q.editions });
    if let (Some(o), Some(e)) = (params.as_object_mut(), extra.as_object()) {
        o.extend(e.clone());
    }
    params["run"] = json!(run);
    let a = app.clone();
    let job = app
        .jobs
        // ISO builds as many at a time as Image settings allows (1 by default): each needs
        // about three times its download (some 26 GB) on the work volume while it runs.
        .spawn_in_lane("media", "media", &title, by, params, move |log| media_job(a, log, q, run))
        .await?;
    Ok(job)
}

/// A Windows media build's work, its worker link and placement read when it starts - also
/// what a queued build runs after a restart.
pub(crate) async fn media_job(app: AppState, log: crate::jobs::JobLog, q: MediaBuild, run: String) -> anyhow::Result<()> {
    let p = uup::product(&q.product).ok_or_else(|| anyhow::anyhow!("no product {}", q.product))?;
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let link = worker_link(&app).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let pl = bake.resolve(&app.pve).await?;
    let req = media::Request { product: p, uuid: q.uuid, build: q.build, lang: q.lang, editions: q.editions, run };
    media::build(&app.pve, &app.db, &log, &app.web, &app.config.data_dir.join("work"), &pl, link, req).await.map(|_| ())
}

// ---- the studio's own version and updates ----

#[derive(Deserialize, Default)]
struct VersionQuery {
    #[serde(default)]
    fresh: Option<String>,
}

/// This build, GitHub's releases and the update settings.
async fn studio_version(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<VersionQuery>) -> ApiResult<impl IntoResponse> {
    let s: update::UpdateSettings = settings::load(&app.db, "update").await.unwrap_or_default();
    let mut v = update::status(&app.web, q.fresh.is_some(), s.development()).await;
    v["auto"] = json!(s.auto);
    Ok(Json(v))
}

#[derive(Deserialize)]
struct UpdateBody {
    tag: String,
}

/// Installs a release: an admin action, one at a time.
async fn studio_update(State(app): State<AppState>, user: User, Json(q): Json<UpdateBody>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let busy: Option<(String,)> = sqlx::query_as("SELECT title FROM jobs WHERE status IN ('queued', 'running') AND kind = 'update'").fetch_optional(&app.db).await?;
    if let Some((t,)) = busy {
        return Err(ApiError::new(StatusCode::CONFLICT, format!("{t} is running already")));
    }
    let id = start_update(&app, &q.tag, &user.session.user).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": id }))))
}

pub async fn start_update(app: &AppState, tag: &str, by: &str) -> anyhow::Result<String> {
    let title = format!("Update the studio to {}", tag.trim_start_matches('v'));
    let (a, t) = (app.clone(), tag.to_owned());
    app.jobs.spawn("update", &title, by, json!({ "tag": tag }), move |log| update_job(a, log, t)).await
}

/// The studio's update - also what a queued one runs after a restart.
pub(crate) async fn update_job(app: AppState, log: crate::jobs::JobLog, tag: String) -> anyhow::Result<()> {
    let id = log.id().to_owned();
    update::run(app.web.clone(), app.config.data_dir.clone(), log, app.jobs.clone(), id, tag).await
}

async fn get_update_settings(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: update::UpdateSettings = settings::load(&app.db, "update").await.unwrap_or_default();
    Ok(Json(s))
}

async fn put_update_settings(State(app): State<AppState>, user: User, Json(s): Json<update::UpdateSettings>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    settings::save(&app.db, "update", &s).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn media_isos(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    Ok(Json(live_media_isos(&app).await))
}

/// The ISOs the studio built that are still in PVE - one deleted in PVE (or by a clean-up)
/// drops out of the record too, so nothing claims "built" for what is gone.
pub async fn live_media_isos(app: &AppState) -> Vec<media::MediaIso> {
    let list: Vec<media::MediaIso> = settings::load(&app.db, "media_isos").await.unwrap_or_default();
    let Ok(res) = app.pve.resources().await else { return list };
    let mut have = std::collections::HashSet::new();
    for s in res.iter().filter(|r| r.kind == "storage" && r.has_content("iso")) {
        let (Some(node), Some(storage)) = (s.node.as_deref(), s.storage.as_deref()) else { continue };
        match app.pve.storage_content(node, storage, "iso").await {
            Ok(v) => have.extend(v.into_iter().map(|v| v.volid)),
            // A storage that does not answer: keep the record rather than drop a real ISO.
            Err(_) => return list,
        }
    }
    let live: Vec<media::MediaIso> = list.iter().filter(|i| have.contains(&i.volid)).cloned().collect();
    if live.len() != list.len() {
        let _ = settings::save(&app.db, "media_isos", &live).await;
    }
    live
}

// ---- labs ----

async fn list_labs(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    Ok(Json(labs::list(&app.db).await?))
}

#[derive(Deserialize)]
struct LabBody {
    name: String,
    #[serde(default)]
    state: serde_json::Value,
    #[serde(default)]
    revision: i64,
}

fn lab_json(l: labs::LabRow) -> serde_json::Value {
    json!({
        "id": l.id, "name": l.name, "revision": l.revision, "updated_by": l.updated_by,
        "updated_at": l.updated_at, "state": serde_json::from_str::<serde_json::Value>(&l.state).unwrap_or_default(),
    })
}

async fn create_lab(State(app): State<AppState>, user: User, Json(b): Json<LabBody>) -> ApiResult<impl IntoResponse> {
    let name = b.name.trim();
    if name.is_empty() {
        return Err(ApiError::bad_request("a lab needs a name"));
    }
    // One design for the whole studio: when there is one, that is the answer - two tabs
    // signing in at once must not make two.
    if let Some(first) = labs::list(&app.db).await?.into_iter().next()
        && let Some(l) = labs::get(&app.db, &first.id).await?
    {
        return Ok((StatusCode::OK, Json(lab_json(l))));
    }
    let state = if b.state.is_null() { "{}".to_owned() } else { b.state.to_string() };
    let l = labs::create(&app.db, name, &state, &user.session.user).await?;
    Ok((StatusCode::CREATED, Json(lab_json(l))))
}

async fn get_lab(State(app): State<AppState>, _user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    let l = labs::get(&app.db, &id).await?.ok_or_else(|| ApiError::not_found("no such lab"))?;
    Ok(Json(lab_json(l)))
}

async fn save_lab(State(app): State<AppState>, user: User, Path(id): Path<String>, Json(b): Json<LabBody>) -> ApiResult<impl IntoResponse> {
    let name = b.name.trim();
    if name.is_empty() {
        return Err(ApiError::bad_request("a lab needs a name"));
    }
    match labs::save(&app.db, &id, name, &b.state.to_string(), b.revision, &user.session.user).await? {
        Some(rev) => Ok(Json(json!({ "revision": rev }))),
        None => {
            let current = labs::get(&app.db, &id).await?.ok_or_else(|| ApiError::not_found("no such lab"))?;
            Err(ApiError::new(
                StatusCode::CONFLICT,
                format!("{} saved this lab in the meantime (revision {}) - reload it", current.updated_by, current.revision),
            ))
        }
    }
}

async fn delete_lab(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    labs::delete(&app.db, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct DeployRequest {
    /// Which of the lab's VMs; empty = every one not built yet.
    #[serde(default)]
    names: Vec<String>,
}

/// One designed VM (the studio's `servers[]` entry) as a build on PVE - what Build-Vms.ps1
/// read out of config.json, mapped: vSwitch → bridge, differencing disk → linked clone,
/// automatic start → start with the node.
/// The join account that applies to a designed VM - the studio's effectiveDomainJoinAccount:
/// the image may refuse, "use for every VM" wins when there is exactly one account, else
/// the VM's own attachment.
fn domain_join_for(s: &serde_json::Value, state: &serde_json::Value) -> Option<crate::guest::DomainJoin> {
    let image = s["imageId"].as_str().unwrap_or("");
    if catalog::linux(image).is_some_and(|i| !i.domain_join) {
        return None;
    }
    let accounts = state["domainJoinAccounts"].as_array().cloned().unwrap_or_default();
    let acc = if state["defaults"]["domainJoinAllVms"].as_bool().unwrap_or(false) && accounts.len() == 1 {
        accounts[0].clone()
    } else if s["domainJoin"]["enabled"].as_bool().unwrap_or(false) {
        let id = s["domainJoin"]["accountId"].as_str().unwrap_or("");
        accounts.iter().find(|a| a["id"].as_str() == Some(id)).cloned()?
    } else {
        return None;
    };
    let list = |v: &serde_json::Value| -> Vec<String> {
        v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).filter(|x| !x.trim().is_empty()).collect()).unwrap_or_default()
    };
    // A VM's own sudo groups replace the account's (the studio's per-VM override).
    let own = list(&s["djSudoGroups"]);
    Some(crate::guest::DomainJoin {
        domain: acc["domain"].as_str().unwrap_or("").trim().to_owned(),
        user: acc["joinUser"].as_str().unwrap_or("").trim().to_owned(),
        password: acc["joinPassword"].as_str().unwrap_or("").to_owned(),
        ou: s["domainJoin"]["ouPath"].as_str().unwrap_or("").trim().to_owned(),
        sudo_groups: if own.is_empty() { list(&acc["sudoGroups"]) } else { own },
        login_groups: list(&acc["loginGroups"]),
        // The studio's effectiveDomainJoinMode: pinned on the card, else a client with an
        // OU defers (its join needs the OU's rights after OOBE), everything else specialize.
        mode: match s["domainJoin"]["mode"].as_str() {
            Some(m @ ("specialize" | "deferred")) => m.to_owned(),
            _ => {
                let client = image.starts_with("w11-") || image.starts_with("w10-");
                let ou = s["domainJoin"]["ouPath"].as_str().unwrap_or("").trim();
                if client && !ou.is_empty() { "deferred".into() } else { "specialize".into() }
            }
        },
    })
}

/// The Arc principal for a designed VM - effectiveAzureArcPrincipal. hostContext is gone
/// with Hyper-V (it was PowerShell Direct); only service principals onboard.
fn arc_for(s: &serde_json::Value, state: &serde_json::Value) -> Option<crate::guest::AzureArc> {
    let image = s["imageId"].as_str().unwrap_or("");
    if catalog::linux(image).is_some_and(|i| !i.azure_arc) {
        return None;
    }
    let principals = state["azureArcPrincipals"].as_array().cloned().unwrap_or_default();
    let p = if state["defaults"]["azureArcAllVms"].as_bool().unwrap_or(false) && principals.len() == 1 {
        principals[0].clone()
    } else if s["azureArc"]["enabled"].as_bool().unwrap_or(false) {
        let id = s["azureArc"]["principalId"].as_str().unwrap_or("");
        principals.iter().find(|a| a["id"].as_str() == Some(id)).cloned()?
    } else {
        return None;
    };
    if p["authMode"].as_str() != Some("servicePrincipal") {
        return None;
    }
    let f = |k: &str| p[k].as_str().unwrap_or("").trim().to_owned();
    Some(crate::guest::AzureArc {
        auth_mode: "servicePrincipal".into(),
        app_id: f("servicePrincipalAppId"),
        secret: p["servicePrincipalSecret"].as_str().unwrap_or("").to_owned(),
        tenant_id: f("tenantId"),
        subscription_id: f("subscriptionId"),
        resource_group: f("resourceGroup"),
        location: f("location"),
        software_assurance: p["softwareAssurance"].as_bool().unwrap_or(false),
        hotpatch: p["hotpatch"].as_bool().unwrap_or(false),
    })
}

/// The edition a Windows image belongs to - its id without Core or Desktop:
/// ws2025-datacenter-core → ws2025-datacenter, ws2025-datacenter-az-desktop → ws2025-datacenter-az.
fn license_edition(image: &str) -> &str {
    image.strip_suffix("-core").or_else(|| image.strip_suffix("-desktop")).unwrap_or(image)
}

/// The Windows licenses blade: the key of the licence the VM is attached to, when the VM's
/// image is of that licence's edition; "" otherwise (the gold's KMS client key stays).
fn license_for(s: &serde_json::Value, state: &serde_json::Value) -> String {
    let image = s["imageId"].as_str().unwrap_or("");
    let lid = s["windowsLicense"]["licenseId"].as_str().unwrap_or("");
    if lid.is_empty() {
        return String::new();
    }
    state["windowsLicenses"]
        .as_array()
        .and_then(|l| {
            l.iter().find(|x| {
                // A key serves an edition - Core and Desktop alike; one image (imageId) before.
                x["id"].as_str() == Some(lid)
                    && (x["imageId"].as_str() == Some(image)
                        || x["edition"].as_str().is_some_and(|e| !e.is_empty() && license_edition(image) == e))
            })
        })
        .and_then(|x| x["productKey"].as_str())
        .map(|k| k.trim().to_uppercase())
        .filter(|k| crate::windows::product_key_ok(k))
        .unwrap_or_default()
}

/// WinGet ships with Windows 11 and Windows Server 2025 with the Desktop Experience - not
/// with Server 2022 and older, and not with Server Core.
fn winget_capable(image_id: &str) -> bool {
    image_id.starts_with("w11-") || (image_id.starts_with("ws2025-") && image_id.ends_with("-desktop"))
}

fn spec_from_design(s: &serde_json::Value, state: &serde_json::Value, lab_name: &str, gold_id: &str, default_bridge: &str) -> VmSpec {
    let defaults = &state["defaults"];
    let str_of = |k: &str| s[k].as_str().unwrap_or("").trim().to_owned();
    // AD DS forces it, as the card shows it (isBuiltInAdminOnly) - the card's own flag stays
    // as it was, so the role decides here too.
    let has_feature = |name: &str| s["windowsFeatures"].as_array().is_some_and(|f| f.iter().any(|x| x.as_str() == Some(name)));
    let ad_ds = has_feature("AD-Domain-Services");
    let builtin_admin = s["builtInAdminOnly"].as_bool().unwrap_or(false) || ad_ds;
    let user = if builtin_admin { "Administrator".to_owned() } else { str_of("localUserName") };
    let bridge = str_of("switchName");
    // Hardware: the design's defaults (VM settings), or the card's own under "Override the
    // defaults" (CPU type, nesting, network queues).
    let hw: crate::hardware::Defaults = serde_json::from_value(defaults["hardware"].clone()).unwrap_or_default();
    let own = s["hwOverride"].as_bool() == Some(true);
    let pick = |k: &str, d: &str| if own { s[k].as_str().filter(|v| !v.is_empty()).unwrap_or(d).to_owned() } else { d.to_owned() };
    let cpu_type = pick("cpuType", &hw.cpu);
    // A toggle the card saved as "on" (its checkbox value, before 2026-10-07) is on, as the
    // card showed it.
    let on = |v: &serde_json::Value| v.as_bool().or_else(|| v.as_str().map(|x| x == "on" || x == "true"));
    VmSpec {
        name: str_of("name").to_lowercase(),
        card: str_of("_id"),
        gold: gold_id.to_owned(),
        cores: s["cpuCount"].as_u64().unwrap_or(2).max(1) as u32,
        memory_mb: (s["memoryGB"].as_f64().unwrap_or(4.0) * 1024.0) as u32,
        // The system disk is the gold's, at the size it was baked with.
        disk_gb: None,
        // Linked only when asked for in so many words: a full copy is the default.
        linked: s["useDifferencingDisk"].as_bool().unwrap_or(false) && s["linkedCloneChosen"].as_bool().unwrap_or(false),
        // The card's placement, else General Settings', else the gold's (empty).
        node: [str_of("pveNode"), defaults["pveNode"].as_str().unwrap_or("").to_owned()].into_iter().find(|v| !v.is_empty()).unwrap_or_default(),
        storage: [str_of("pveStorage"), defaults["pveStorage"].as_str().unwrap_or("").to_owned()].into_iter().find(|v| !v.is_empty()).unwrap_or_default(),
        bridge: if bridge.is_empty() { default_bridge.to_owned() } else { bridge },
        vlan: s["vlanId"].as_u64().map(|v| v as u16),
        ip: str_of("ipAddress"),
        prefix: s["prefixLength"].as_u64().unwrap_or(24) as u8,
        gateway: str_of("defaultGateway"),
        dns: s["dnsServers"].as_array().map(|a| a.iter().filter_map(|d| d.as_str().map(str::to_owned)).filter(|d| !d.is_empty()).collect()).unwrap_or_default(),
        search: String::new(),
        user: if user.is_empty() { "admin".into() } else { user },
        password: str_of("localUserPassword"),
        password_never_expires: s["passwordNeverExpires"].as_bool().unwrap_or(true),
        ssh_key: str_of("sshAuthorizedKey"),
        packages: s["linuxPackages"].as_array().map(|a| a.iter().filter_map(|d| d.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
        data_disks: s["additionalDisks"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|d| vms::DataDisk {
                        size_gb: d["sizeGB"].as_u64().or_else(|| d["sizeGB"].as_str().and_then(|v| v.parse().ok())).unwrap_or(100) as u32,
                        storage: String::new(),
                        letter: d["letter"].as_str().unwrap_or("").to_owned(),
                        file_system: d["fileSystem"].as_str().unwrap_or("NTFS").to_owned(),
                        label: d["label"].as_str().unwrap_or("").to_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        start_after: s["startAfterCreate"].as_bool().unwrap_or(true),
        onboot: matches!(s["automaticStartAction"].as_str(), Some("Start") | Some("StartIfRunning")),
        extra_nics: s["nics"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|n| vms::ExtraNic {
                        name: n["name"].as_str().unwrap_or("").to_owned(),
                        bridge: n["switchName"].as_str().filter(|b| !b.is_empty()).unwrap_or(default_bridge).to_owned(),
                        vlan: n["vlanId"].as_u64().map(|v| v as u16),
                        ip: n["ipAddress"].as_str().unwrap_or("").trim().to_owned(),
                        prefix: n["prefixLength"].as_u64().unwrap_or(24) as u8,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        // Azure Local and the Hyper-V role run their own hypervisor (Build-Vms'
        // Test-ServerWantsNestedVirtualization): nested whatever the defaults say.
        nested: str_of("imageId") == "azl" || has_feature("Hyper-V") || if own { s["nestedVirtualization"].as_bool().unwrap_or(hw.nested) } else { hw.nested },
        cpu_type: if cpu_type == "auto" { String::new() } else { cpu_type },
        security_flags: hw.security_flags != "off",
        ksm: hw.ksm,
        queues: if own { on(&s["netQueues"]).unwrap_or(hw.queues != "off") } else { hw.queues != "off" },
        protection: hw.protection,
        startup_delay: s["automaticStartDelay"].as_u64().unwrap_or(0) as u32,
        vtpm: s["enableVtpm"].as_bool().unwrap_or(false),
        domain_join: domain_join_for(s, state),
        arc: arc_for(s, state),
        product_key: license_for(s, state),
        // Only when the section is switched on; ids as WinGet writes them, nothing else.
        winget_apps: if s["wingetEnabled"].as_bool() == Some(true) && winget_capable(s["imageId"].as_str().unwrap_or("")) {
            s["wingetApps"].as_array().into_iter().flatten()
                .filter_map(|a| {
                    let id = a["id"].as_str()?.trim();
                    let ok = !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c));
                    ok.then(|| crate::vms::WingetApp { id: id.to_owned(), over: a["override"].as_str().unwrap_or("").trim().to_owned() })
                })
                .collect()
        } else {
            vec![]
        },
        nic_name: str_of("nicName"),
        windows_features: s["windowsFeatures"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
        include_management_tools: s["includeManagementTools"].as_bool().unwrap_or(true),
        // Rsat.PrintAndDocumentServices.Tools is gone since Windows 11 24H2 - Print Management
        // is Print.Management.Console there; a design saved before asks for the new name.
        rsat: s["rsatCapabilities"]
            .as_array()
            .map(|a| {
                let mut v: Vec<String> = Vec::new();
                for x in a.iter().filter_map(|x| x.as_str()) {
                    let x = if x == "Rsat.PrintAndDocumentServices.Tools~~~~0.0.1.0" { "Print.Management.Console~~~~0.0.1.0" } else { x };
                    if !v.iter().any(|y| y == x) {
                        v.push(x.to_owned());
                    }
                }
                v
            })
            .unwrap_or_default(),
        app_compat: s["appCompatFod"].as_bool().unwrap_or(false),
        client_features: s["clientFeatures"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
        // The design: removeBuiltInApps on, removeApps the picked subset or null for all of them.
        remove_apps: if s["removeBuiltInApps"].as_bool().unwrap_or(false) {
            match s["removeApps"].as_array() {
                Some(a) => a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
                None => windows::APP_REMOVAL.iter().map(|a| a.to_string()).collect(),
            }
        } else {
            vec![]
        },
        fod: None,
        pool: str_of("pvePool"),
        // The card keeps them as typed ("prod, sql"); an imported design may carry a list.
        tags: match &s["pveTags"] {
            serde_json::Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
            serde_json::Value::String(t) => t.split([',', ';', ' ']).map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned).collect(),
            _ => vec![],
        },
        lab: Some(lab_name.to_owned()),
    }
}

/// The FoD ISO a VM's capabilities come from: its release's (Windows 11, Server 2025 or
/// Server 2022, by the gold), when one is set and the studio can read it.
async fn fod_plan(app: &AppState, gold: &golds::GoldRow) -> Option<fod::FodPlan> {
    let s: fod::FodSettings = settings::load(&app.db, "fod").await.ok()?;
    let m: serde_json::Value = serde_json::from_str(&gold.manifest).unwrap_or_default();
    let client = m["installationType"].as_str() == Some("Client") || m["requiresTpm"].as_bool() == Some(true);
    let volid = s.for_gold(client, m["build"].as_str().unwrap_or("")).to_owned();
    if volid.is_empty() {
        return None;
    }
    let media = fod::inspect(&iso_path(app, &volid)?, &app.config.data_dir.join("fod-cache.json")).await.ok()?;
    Some(fod::FodPlan { volid, root: media.root, marker: media.marker })
}

async fn deploy_lab(State(app): State<AppState>, user: User, Path(id): Path<String>, Json(req): Json<DeployRequest>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let lab = labs::get(&app.db, &id).await?.ok_or_else(|| ApiError::not_found("no such lab"))?;
    let state: serde_json::Value = serde_json::from_str(&lab.state).unwrap_or_default();
    let servers = state["servers"].as_array().cloned().unwrap_or_default();
    let golds = golds::list(&app.db).await?;
    let bake: BakeSettings = settings::load(&app.db, "bake").await?;
    let default_bridge = bake.resolve(&app.pve).await.map(|p| p.bridge).unwrap_or_else(|_| "vmbr0".into());
    let res = app.pve.resources().await.map_err(ApiError::from)?;
    let mut existing = vms::list(&app.db).await?;
    // A VM removed in Proxmox VE frees its card: it is built again like one never built.
    let gone = vms::mark_gone(&app.db, &existing, &res).await?;
    existing.retain(|v| !gone.contains(&v.id));
    let guests = res.into_iter().filter(|r| r.kind == "qemu" || r.kind == "lxc").collect::<Vec<_>>();

    // Everything is checked before anything is built, as Build-Vms' preflight did.
    let mut plan = Vec::new();
    let mut problems = Vec::new();
    for s in &servers {
        let name = s["name"].as_str().unwrap_or("").trim().to_lowercase();
        if name.is_empty() || (!req.names.is_empty() && !req.names.contains(&name)) {
            continue;
        }
        // A VM is the card's own when the card built it; any other VM of that name blocks the build.
        let card = s["_id"].as_str().unwrap_or("");
        if let Some(v) = existing.iter().find(|v| v.name == name && v.status != "failed") {
            if vm_card(v) == card {
                continue;
            }
            problems.push(format!("{name}: name already in use - the studio built a VM called {name}{} from another card", v.vmid.map(|id| format!(" (VM {id} on {})", v.node)).unwrap_or_default()));
            continue;
        }
        if let Some(g) = guests.iter().find(|g| g.name.as_deref().map(str::to_lowercase).as_deref() == Some(name.as_str())) {
            problems.push(format!("{name}: name already in use - {} {} on {} in Proxmox VE is called {name}", if g.kind == "lxc" { "CT" } else { "VM" }, g.vmid.unwrap_or_default(), g.node.as_deref().unwrap_or("?")));
            continue;
        }
        let image = s["imageId"].as_str().unwrap_or("");
        let lang = s["goldLanguage"].as_str().unwrap_or("");
        let pin = s["goldId"].as_str().unwrap_or("");
        let rel = s["goldRelease"].as_str().unwrap_or("");
        // The VM's gold line: a CIS level is part of it (0 = the plain golds).
        let cis = s["goldCis"].as_u64().unwrap_or(0) as u8;
        // A new VM starts without a gold until one is picked on its card.
        if image.is_empty() && pin.is_empty() {
            problems.push(format!("{name}: no gold picked - pick one under Identity › Gold"));
            continue;
        }
        let Some(gold) = golds::resolve(&golds, image, lang, pin, rel, cis) else {
            let cis_txt = if cis > 0 { format!("CIS L{cis}") } else { String::new() };
            let what = if !pin.is_empty() { format!("pinned gold {pin}") } else { [image, rel, lang, &cis_txt].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" ") };
            problems.push(format!("{name}: no ready gold for {what} - bake one under Golds"));
            continue;
        };
        let mut spec = spec_from_design(s, &state, &lab.name, &gold.id, &default_bridge);
        if gold.os == "windows" && (!spec.rsat.is_empty() || spec.app_compat) {
            spec.fod = fod_plan(&app, gold).await;
        }
        // vTPM comes from the gold's sidecar too: Windows 11 does not install without one.
        let m: serde_json::Value = serde_json::from_str(&gold.manifest).unwrap_or_default();
        if m["requiresTpm"].as_bool().unwrap_or(false) {
            spec.vtpm = true;
        }
        // A W11 CIS gold turns VBS on (18.9.5): nested and a vTPM whatever the defaults say.
        if vms::cis_needs_vbs(&m) {
            spec.nested = true;
            spec.vtpm = true;
        }
        // A gold baked Hotpatch ready has VBS on: it runs only with nested virtualization.
        if vms::hotpatch_gold(&m) {
            spec.nested = true;
        }
        if let Err(e) = vms::win_cis_hardware_ok(&m, &spec) {
            problems.push(format!("{name}: {e:#}"));
            continue;
        }
        if let Err(e) = spec.validate() {
            problems.push(format!("{name}: {e:#}"));
            continue;
        }
        plan.push(spec);
    }
    if !problems.is_empty() {
        return Err(ApiError::bad_request(problems.join("; ")));
    }
    if plan.is_empty() {
        return Err(ApiError::bad_request("nothing to build - every VM of this lab exists already"));
    }

    let mut jobs = Vec::new();
    for spec in plan {
        // A VM that failed before is built again under a fresh row.
        sqlx::query("UPDATE vms SET status = 'removed' WHERE name = ? AND status = 'failed'").bind(&spec.name).execute(&app.db).await?;
        let vm_id = uuid::Uuid::new_v4().to_string();
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        sqlx::query("INSERT INTO vms (id, name, lab_id, gold_id, status, spec, created_at) VALUES (?, ?, ?, ?, 'building', ?, ?)")
            .bind(&vm_id)
            .bind(&spec.name)
            .bind(&lab.id)
            .bind(&spec.gold)
            .bind(serde_json::to_string(&spec).unwrap_or_default())
            .bind(&now)
            .execute(&app.db)
            .await?;
        let (pve, db, work) = (app.pve.clone(), app.db.clone(), app.config.data_dir.join("work"));
        let (vid, sp) = (vm_id.clone(), spec.clone());
        let job = app
            .jobs
            .spawn("deploy", &format!("Build {}", spec.name), &user.session.user, json!({ "vm": vm_id, "lab": lab.id }), move |log| {
                vms::deploy(pve, db, work, log, vid, sp)
            })
            .await?;
        sqlx::query("UPDATE vms SET job_id = ? WHERE id = ?").bind(&job).bind(&vm_id).execute(&app.db).await?;
        keep_deploy_secrets(&app, &job, &spec).await;
        jobs.push(json!({ "job": job, "vm": vm_id, "name": spec.name }));
    }
    Ok((StatusCode::ACCEPTED, Json(json!({ "jobs": jobs }))))
}


// ---- maintenance windows ----

async fn get_maintenance(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: maintenance::MaintenanceSettings = settings::load(&app.db, "maintenance").await?;
    let now = chrono::Local::now().naive_local();
    Ok(Json(json!({
        "settings": s,
        "open": s.open_at(now).map(|t| t.format("%H:%M").to_string()),
        "next": s.next_open(now).map(|t| t.format("%Y-%m-%dT%H:%M").to_string()),
        "zone": std::fs::read_to_string("/etc/timezone").unwrap_or_default().trim(),
    })))
}

async fn put_maintenance(State(app): State<AppState>, user: User, Json(s): Json<maintenance::MaintenanceSettings>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    s.check().map_err(ApiError::bad_request)?;
    settings::save(&app.db, "maintenance", &s).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- Windows auto-update ----

/// The settings, the runs, and for every Windows gold whether it can follow and does.
async fn get_auto_update(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let s: autoupdate::AutoUpdateSettings = settings::load(&app.db, "auto_update").await?;
    let isos = live_media_isos(&app).await;
    let mut golds_out = serde_json::Map::new();
    for g in golds::list(&app.db).await?.into_iter().filter(|g| g.os == "windows" && g.status == "ready") {
        let on = serde_json::from_str::<windows::WinBakeOptions>(&g.options).is_ok_and(|o| o.keep_current);
        let v = match autoupdate::eligibility(&g, &isos) {
            Ok((p, iso)) => json!({ "on": on, "can": true, "product": p.name, "insider": p.insider, "build": iso.build, "iso": iso.volid }),
            Err(why) => json!({ "on": on, "can": false, "why": why }),
        };
        golds_out.insert(g.id.clone(), v);
    }
    let runs = autoupdate::list_runs(&app.db).await?;
    let runs: Vec<serde_json::Value> = runs
        .into_iter()
        .map(|r| {
            let followers: serde_json::Value = serde_json::from_str(&r.golds).unwrap_or_default();
            json!({
                "id": r.id, "source_iso": r.source_iso, "product": uup::product(&r.product).map(|p| p.name).unwrap_or(""),
                "from": r.from_build, "to": r.to_build, "release": r.release, "step": r.step, "new_iso": r.new_iso,
                "golds": followers, "job": r.job_id, "error": r.error, "failed_step": r.failed_step, "force": r.force != 0,
                "created_at": r.created_at, "updated_at": r.updated_at,
            })
        })
        .collect();
    let w: maintenance::MaintenanceSettings = settings::load(&app.db, "maintenance").await?;
    let now = chrono::Local::now().naive_local();
    Ok(Json(json!({
        "settings": s, "runs": runs, "golds": golds_out,
        "plan": autoupdate::plan(&app).await,
        "window_open": w.open_at(now).is_some(),
        "next_window": w.next_open(now).map(|t| t.format("%Y-%m-%dT%H:%M").to_string()),
    })))
}

async fn put_auto_update(State(app): State<AppState>, user: User, Json(s): Json<autoupdate::AutoUpdateSettings>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    if !(1..=10).contains(&s.keep_golds) {
        return Err(ApiError::bad_request("keep 1 to 10 golds per kind"));
    }
    settings::save(&app.db, "auto_update", &s).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn check_auto_update(State(app): State<AppState>, user: User) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let made = autoupdate::check(&app).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(json!({ "found": made })))
}

async fn start_run(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    autoupdate::start_now(&app.db, &id).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn retry_run(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    autoupdate::retry(&app.db, &id).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn dismiss_run(State(app): State<AppState>, user: User, Path(id): Path<String>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    autoupdate::dismiss(&app.db, &id).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct KeepCurrent {
    on: bool,
}

/// Keep current on a Windows gold: it follows its ISO's product from now on.
async fn set_keep_current(State(app): State<AppState>, user: User, Path(id): Path<String>, Json(q): Json<KeepCurrent>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    let g = golds::get(&app.db, &id).await?.ok_or_else(|| ApiError::not_found("no such gold"))?;
    let mut opt: windows::WinBakeOptions = serde_json::from_str(&g.options).map_err(|_| ApiError::bad_request("only Windows golds follow a product"))?;
    if q.on {
        autoupdate::eligibility(&g, &live_media_isos(&app).await).map_err(ApiError::bad_request)?;
    }
    opt.keep_current = q.on;
    sqlx::query("UPDATE golds SET options = ? WHERE id = ?").bind(serde_json::to_string(&opt).unwrap_or_default()).bind(&id).execute(&app.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct IsoKeepCurrent {
    volid: String,
    on: bool,
}

/// Keep current on an ISO the studio built: it follows its product, golds or not.
async fn set_iso_keep_current(State(app): State<AppState>, user: User, Json(q): Json<IsoKeepCurrent>) -> ApiResult<impl IntoResponse> {
    user.require(&app, "/vms", "VM.Allocate").await?;
    if q.on {
        let isos = live_media_isos(&app).await;
        let iso = isos.iter().find(|i| i.volid == q.volid).ok_or_else(|| ApiError::bad_request("Only ISOs built under Windows media know their product"))?;
        if !uup::product(&iso.product).is_some_and(|p| p.listed) {
            return Err(ApiError::bad_request("This ISO's product has no build line to follow"));
        }
    }
    autoupdate::set_iso_keep_current(&app.db, &q.volid, q.on).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(StatusCode::NO_CONTENT)
}

// ---- mail and notifications ----

async fn get_mail(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let m: mail::MailSettings = settings::load(&app.db, "mail").await?;
    let st: notify::MailStatus = settings::load(&app.db, "mail_status").await?;
    let log = mail::log(&app.db, 25).await?;
    let themes: Vec<_> = mail::themes().into_iter().map(|(id, name)| json!({ "id": id, "name": name })).collect();
    Ok(Json(json!({ "settings": m, "status": st, "log": log, "themes": themes })))
}

#[derive(Deserialize)]
struct PreviewQuery {
    #[serde(default)]
    theme: String,
}

/// A sample mail in a theme, as the Mail card's preview shows it (icons inlined).
async fn mail_preview(State(app): State<AppState>, _user: User, axum::extract::Query(q): axum::extract::Query<PreviewQuery>) -> ApiResult<impl IntoResponse> {
    let url = notify::studio_url(&app).await;
    let host = std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_owned()).unwrap_or_default();
    let html = mail::preview(if q.theme.is_empty() { mail::DEFAULT_THEME } else { &q.theme }, &url, &host);
    Ok(([(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"), (axum::http::header::CACHE_CONTROL, "no-store")], html))
}

async fn put_mail(State(app): State<AppState>, user: User, Json(m): Json<mail::MailSettings>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    m.check().map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    settings::save(&app.db, "mail", &m).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Sends a test mail with the settings as given (saved or not), and says what the smart
/// host answered.
async fn test_mail(State(app): State<AppState>, user: User, Json(m): Json<mail::MailSettings>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    let reply = notify::test(&app, &m, &user.session.user).await.map_err(|e| ApiError::bad_request(format!("{e:#}")))?;
    Ok(Json(json!({ "reply": reply })))
}

async fn get_notify(State(app): State<AppState>, _user: User) -> ApiResult<impl IntoResponse> {
    let n: notify::NotifySettings = settings::load(&app.db, "notify").await?;
    Ok(Json(json!({ "events": n.all() })))
}

#[derive(Deserialize)]
struct NotifyBody {
    events: std::collections::BTreeMap<String, bool>,
}

async fn put_notify(State(app): State<AppState>, user: User, Json(b): Json<NotifyBody>) -> ApiResult<impl IntoResponse> {
    require_admin(&app, &user).await?;
    // Only what differs from the default is kept, so a later default change still reaches it.
    let events = b
        .events
        .into_iter()
        .filter(|(k, v)| notify::EVENTS.iter().any(|e| e.0 == k && e.3 != *v))
        .collect();
    settings::save(&app.db, "notify", &notify::NotifySettings { events }).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_domain_controller_signs_in_as_the_built_in_administrator() {
        let state = serde_json::json!({ "defaults": {} });
        let card = |features: serde_json::Value, only: bool| {
            serde_json::json!({ "name": "DC-01", "_id": "c1", "localUserName": "ops", "builtInAdminOnly": only, "windowsFeatures": features })
        };
        // AD DS forces it, though the card's own flag stayed off.
        assert_eq!(spec_from_design(&card(serde_json::json!(["AD-Domain-Services", "DNS"]), false), &state, "lab", "g", "vmbr0").user, "Administrator");
        assert_eq!(spec_from_design(&card(serde_json::json!([]), true), &state, "lab", "g", "vmbr0").user, "Administrator");
        let member = spec_from_design(&card(serde_json::json!(["DNS"]), false), &state, "lab", "g", "vmbr0");
        assert_eq!((member.user.as_str(), member.name.as_str()), ("ops", "dc-01"));
    }

    #[test]
    fn the_hyper_v_role_gets_nested_virtualization() {
        let state = serde_json::json!({ "defaults": {} });
        let card = |features: serde_json::Value| {
            serde_json::json!({ "name": "hv-01", "_id": "c1", "localUserName": "ops", "nestedVirtualization": false, "windowsFeatures": features })
        };
        assert!(spec_from_design(&card(serde_json::json!(["Hyper-V"])), &state, "lab", "g", "vmbr0").nested);
    }
}
