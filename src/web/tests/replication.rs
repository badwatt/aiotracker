use super::*;
use axum::http::Uri;
use axum::routing::any;

const BASE: &str = "https://tracker.example";
const F: Features = Features {
    history: false,
    progress: false,
    ratings: false,
    favourites: true,
};

fn config(service: provider::Service) -> Config {
    Config {
        service,
        client_id: "test".into(),
        token: service.key().into(),
        features: F,
    }
}

fn connect(db: &Connection) {
    for service in [Trakt, Mdblist, Simkl] {
        let cfg = config(service);
        db.execute(
            "INSERT INTO connections SELECT access,?,?,? FROM users",
            params![
                service.key(),
                serde_json::to_string(&cfg).unwrap(),
                cfg.token
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO oauth(binding,tokens,owner) SELECT ?,?,access FROM users",
            params![
                cfg.token,
                json!({"access":"demo","refresh":"demo","expires":4102444800_i64}).to_string()
            ],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO active_trackers SELECT access,'trakt' FROM users",
        [],
    )
    .unwrap();
}
fn active(db: &Connection, account: &str, target: &str) {
    db.execute(
        "INSERT INTO replicas(account,source,target,service,features) VALUES(?,'trakt',?2,?2,?3)",
        params![account, target, serde_json::to_string(&F).unwrap()],
    )
    .unwrap();
}
fn pending(db: &Connection, target: &str) -> usize {
    db.query_row(
        "SELECT count(*) FROM replica_items WHERE target=? AND payload IS NOT NULL",
        [target],
        |r| r.get(0),
    )
    .unwrap()
}
fn event(action: &str, at: i64) -> Event {
    serde_json::from_value(json!({"id":format!("test{at}"),"event":action,"metaId":"tt1","at":at}))
        .unwrap()
}
async fn wait_for(app: &App<Remote>, target: &str, n: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while pending(&*app.db.lock().await, target) != n {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn confirmed_preview_only_copies_missing_rows_and_tracks_both_sources() {
    let phase = Arc::new(AtomicUsize::new(0));
    let version = phase.clone();
    let primary = listen(Router::new().fallback(any(move |uri: Uri| {
        let n = version.load(Ordering::SeqCst);
        async move {
            Json(match uri.path() {
                "/sync/last_activities" => json!({"all":n}),
                "/sync/watchlist/movies/rank/asc" => {
                    let mut items = vec![
                        json!({"movie":{"ids":{"imdb":"tt1"}}}),
                        json!({"movie":{"ids":{"imdb":"tt2"}}}),
                        json!({"movie":{"ids":{"imdb":"tt3"}}}),
                    ];
                    if n > 0 {
                        items.remove(0);
                        items.push(json!({"movie":{"ids":{"imdb":"tt4"}}}));
                    }
                    Value::Array(items)
                }
                "/sync/watchlist/shows/rank/asc" => json!([]),
                "/sync/watchlist/remove" => json!({"deleted":{"movies":1}}),
                _ => panic!("unexpected primary request"),
            })
        }
    })))
    .await;
    let log = Arc::new(Mutex::new(Vec::new()));
    let writes = log.clone();
    let target = listen(Router::new().fallback(any(
        move |method: axum::http::Method, uri: Uri, body: Bytes| {
            let writes = writes.clone();
            async move {
                if method == axum::http::Method::POST {
                    writes.lock().await.push((
                        uri.path().to_string(),
                        serde_json::from_slice::<Value>(&body).unwrap(),
                    ));
                    return Json(json!({"success":true}));
                }
                Json(match uri.path() {
                    "/sync/last_activities" => json!({"all":"v1"}),
                    "/watchlist/items" => {
                        json!({"movies":[{"ids":{"imdb":"tt1"}},{"ids":{"imdb":"tt9"}}]})
                    }
                    _ => panic!("unexpected secondary request"),
                })
            }
        },
    )))
    .await;
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let site = listen(
        router(
            app.clone(),
            ADMIN_EMAIL.into(),
            ADMIN_PASSWORD.into(),
            BASE.into(),
            false,
        )
        .await
        .unwrap(),
    )
    .await;
    let http = client();
    let cookie = cookie_pair(&login(&http, &site, BASE, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let manifest: String = {
        let db = app.db.lock().await;
        connect(&db);
        db.query_row("SELECT manifest FROM users", [], |r| r.get(0))
            .unwrap()
    };
    let mut remote = Remote::new(config(Trakt)).unwrap();
    remote.test_origin(&primary);
    app.install(&manifest, remote).await;
    app.replication
        .origins
        .lock()
        .await
        .insert("mdblist".into(), target);
    let post_form = |path: &str| {
        http.post(format!("{site}{path}"))
            .header("origin", BASE)
            .header("cookie", &cookie)
    };
    let preview = post_form("/replicas/preview")
        .form(&[("service", "mdblist"), ("favourites", "on")])
        .send()
        .await
        .unwrap();
    assert_eq!(preview.status(), 200);
    let html = preview.text().await.unwrap();
    assert!(html.contains("+2</strong>"));
    assert!(html.contains("Entradas exclusivas de MDBList que se conservarán: 1"));
    assert!(log.lock().await.is_empty());
    let nonce = html
        .split_once("name=\"nonce\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let action = |verb: &str, token: &str| {
        post_form("/replicas").form(&[("service", "mdblist"), ("action", verb), ("nonce", token)])
    };
    assert_eq!(
        action("confirm", "wrong").send().await.unwrap().status(),
        409
    );
    assert_eq!(action("confirm", nonce).send().await.unwrap().status(), 303);
    wait_for(&app, "mdblist", 0).await;
    assert_eq!(action("confirm", nonce).send().await.unwrap().status(), 409);
    {
        let sent = log.lock().await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "/watchlist/items/add");
        let mut ids = sent[0].1["movies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["ids"]["imdb"].as_str().unwrap())
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(ids, ["tt2", "tt3"]);
    }
    let limited = listen(Router::new().fallback(any(|| async {
        (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "120")])
    })))
    .await;
    app.replication
        .origins
        .lock()
        .await
        .insert("simkl".into(), limited);
    active(&*app.db.lock().await, &digest(&manifest), "simkl");
    assert_eq!(action("pause", "").send().await.unwrap().status(), 303);
    phase.store(1, Ordering::SeqCst);
    app.refresh(&manifest).await.unwrap();
    app.refresh(&manifest).await.unwrap();
    assert_eq!(
        pending(&*app.db.lock().await, "mdblist"),
        1,
        "absence is not a removal"
    );
    let send = || {
        push(
            State(app.clone()),
            Path((manifest.clone(), "movie".into(), "tt1.json".into())),
            Json(event("unwatchlisted", 500)),
        )
    };
    assert_eq!(send().await.unwrap(), 204);
    assert_eq!(send().await.unwrap(), 204);
    assert_eq!(pending(&*app.db.lock().await, "mdblist"), 2);
    assert_eq!(log.lock().await.len(), 1);
    assert_eq!(action("resume", "").send().await.unwrap().status(), 303);
    wait_for(&app, "mdblist", 0).await;
    assert_eq!(log.lock().await.len(), 3);
    assert_eq!(log.lock().await[2].0, "/watchlist/items/remove");
    {
        let db = app.db.lock().await;
        let (delay,error):(i64,u16)=db.query_row(
            "SELECT cooldown-unixepoch(),error FROM replicas JOIN replica_items USING(target) WHERE target='simkl' AND payload IS NOT NULL AND error IS NOT NULL LIMIT 1",
            [],
            |r|Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(error, 429);
        assert!(delay >= 110);
    }
    assert_eq!(action("stop", "").send().await.unwrap().status(), 303);
    assert_eq!(
        app.account(&manifest).await.unwrap().tracker.name(),
        "trakt"
    );
}

#[tokio::test]
async fn new_only_baseline_and_filtered_activity_survive_rejections() {
    let phase = Arc::new(AtomicUsize::new(0));
    let version = phase.clone();
    let primary = listen(Router::new().fallback(any(move |uri: Uri| {
        let n = version.load(Ordering::SeqCst);
        async move {
            Json(match uri.path() {
                "/sync/last_activities" => json!({"all":n}),
                "/sync/watchlist/movies/rank/asc" => Value::Array(
                    (1..=n + 1)
                        .map(|id| json!({"movie":{"ids":{"imdb":format!("tt{id}")}}}))
                        .collect(),
                ),
                _ => json!([]),
            })
        }
    })))
    .await;
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let site = listen(
        router(
            app.clone(),
            ADMIN_EMAIL.into(),
            ADMIN_PASSWORD.into(),
            BASE.into(),
            false,
        )
        .await
        .unwrap(),
    )
    .await;
    let http = client();
    let cookie = cookie_pair(&login(&http, &site, BASE, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let manifest: String = {
        let db = app.db.lock().await;
        connect(&db);
        db.query_row("SELECT manifest FROM users", [], |r| r.get(0))
            .unwrap()
    };
    let mut remote = Remote::new(config(Trakt)).unwrap();
    remote.test_origin(&primary);
    app.install(&manifest, remote).await;
    let post = |path: &str| {
        http.post(format!("{site}{path}"))
            .header("origin", BASE)
            .header("cookie", &cookie)
    };
    let get = |filter: &str| {
        http.get(format!("{site}/?provider={filter}"))
            .header("cookie", &cookie)
    };
    assert!(
        !get("trakt")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("Filtrar por proveedor")
    );
    let html = post("/replicas/preview")
        .form(&[
            ("service", "mdblist"),
            ("scope", "new"),
            ("favourites", "on"),
        ])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("Activar desde ahora"));
    let nonce = html
        .split_once("name=\"nonce\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let action = |verb: &str| {
        post("/replicas").form(&[("service", "mdblist"), ("action", verb), ("nonce", nonce)])
    };
    phase.store(1, Ordering::SeqCst);
    for verb in ["confirm", "pause"] {
        assert_eq!(action(verb).send().await.unwrap().status(), 303);
    }
    app.refresh(&manifest).await.unwrap();
    let key = digest(&manifest);
    {
        let db = app.db.lock().await;
        replica::push(&db, &key, "trakt", "movie", &event("unwatchlisted", 500)).unwrap();
        assert_eq!(pending(&db, "mdblist"), 0);
        assert_eq!(
            db.query_row("SELECT count(*) FROM replica_items", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            2
        );
    }
    phase.store(2, Ordering::SeqCst);
    app.refresh(&manifest).await.unwrap();
    {
        let db = app.db.lock().await;
        assert_eq!(pending(&db, "mdblist"), 1);
        db.execute(
            "UPDATE replica_items SET error=422,due=? WHERE payload IS NOT NULL",
            [i64::MAX],
        )
        .unwrap();
        db.execute(
            "INSERT INTO replica_items(target,item,stamp,value,payload,attempts,due,error) VALUES('mdblist','fake-tt3-ep2',0,'present',?,2,?,422)",
            params![json!({"event":{"metaId":"tt3"}}).to_string(), i64::MAX],
        )
        .unwrap();
        for _ in 0..31 {
            record_activity_row(&db, &key, "trakt", "pull", "solo principal");
        }
        record_activity_row(&db, "other", "mdblist", "replica", "otra cuenta");
    }
    let html = get("mdblist").send().await.unwrap().text().await.unwrap();
    assert!(
        html.contains("Filtrar por proveedor")
            && html.contains("Réplica activada")
            && html.contains("1 título con rechazos")
            && html.contains("1 título afectado · 2 elementos rechazados")
            && html.contains("Reintentar")
            && html.contains("Descartar")
    );
    assert!(
        !html.contains("solo principal") && !html.contains("otra cuenta") && !html.contains("tt3")
    );
    assert_eq!(
        get("trakt")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .matches("solo principal")
            .count(),
        30
    );
    assert_eq!(action("retry").send().await.unwrap().status(), 303);
    let db = app.db.lock().await;
    assert_eq!(db.query_row("SELECT count(*) FROM replica_items WHERE payload IS NOT NULL AND error IS NULL AND due=0",[],|r|r.get::<_,usize>(0)).unwrap(),2);
    db.execute(
        "UPDATE replica_items SET error=422,due=? WHERE payload IS NOT NULL",
        [i64::MAX],
    )
    .unwrap();
    drop(db);
    assert_eq!(action("discard").send().await.unwrap().status(), 303);
    let db = app.db.lock().await;
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM replica_items WHERE payload IS NOT NULL",
            [],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM replica_items WHERE error IS NOT NULL",
            [],
            |r| r.get::<_, usize>(0)
        )
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn remap_unmatched_episodes_through_provider_search() {
    let target = listen(Router::new().fallback(any(|uri: Uri| async move {
        match uri.path() {
            "/shows/tt1" => Json(json!({"title":"Origen","year":2020,"ids":{"tmdb":42}})),
            "/shows/999/seasons" => Json(json!([
                {"number":1,"episodes":[{"number":1},{"number":2}]},
                {"number":2,"episodes":[]}
            ])),
            "/search/show" => Json(json!([
                {"show":{"title":"Destino","year":2024,"ids":{"tmdb":99,"trakt":999}}},
                {"show":{"title":"Sin ids","year":2025,"ids":{}}}
            ])),
            path => panic!("unexpected request {path}"),
        }
    })))
    .await;
    let mdblist_origin = listen(Router::new().fallback(any(|uri: Uri| async move {
        let query = uri.query().unwrap_or_default();
        assert_eq!(uri.path(), "/search/show");
        if query.contains("quick_search=true") {
            Json(json!({"search":[],"total":0}))
        } else {
            Json(json!({"search":[
                {"title":"Destino","year":2024,"ids":{"tmdbid":99}},
                {"title":"Otra serie","year":2023,"ids":{"tvdbid":77}}
            ],"total":2}))
        }
    })))
    .await;
    let simkl_origin = listen(Router::new().fallback(any(|uri: Uri| async move {
        match uri.path() {
            "/search/id" => Json(json!([
                {"type":"tv","title":"Origen","year":2020,"poster":"20/abc","ids":{"simkl":5}}
            ])),
            "/search/all" => Json(json!([
                {"title":"Destino","year":2024,"endpoint_type":"tv","poster":"21/xyz","ids":{"simkl_id":123,"slug":"destino"}},
                {"title":"Peli","year":2021,"endpoint_type":"movies","ids":{"simkl_id":99}}
            ])),
            path => panic!("unexpected request {path}"),
        }
    })))
    .await;
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    let site = listen(
        router(
            app.clone(),
            ADMIN_EMAIL.into(),
            ADMIN_PASSWORD.into(),
            BASE.into(),
            false,
        )
        .await
        .unwrap(),
    )
    .await;
    let http = client();
    let cookie = cookie_pair(&login(&http, &site, BASE, ADMIN_EMAIL, ADMIN_PASSWORD).await);
    let manifest: String = {
        let db = app.db.lock().await;
        connect(&db);
        let cfg = config(Wetrakr);
        db.execute(
            "INSERT INTO connections SELECT access,?,?,? FROM users",
            params![
                Wetrakr.key(),
                serde_json::to_string(&cfg).unwrap(),
                cfg.token
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO oauth(binding,tokens,owner) SELECT ?,?,access FROM users",
            params![
                cfg.token,
                json!({"access":"demo","refresh":"demo","expires":4102444800_i64}).to_string()
            ],
        )
        .unwrap();
        db.execute("UPDATE active_trackers SET service='wetrakr'", [])
            .unwrap();
        let manifest: String = db
            .query_row("SELECT manifest FROM users", [], |r| r.get(0))
            .unwrap();
        let key = digest(&manifest);
        db.execute(
            "INSERT INTO replicas(account,source,target,service,features,paused) VALUES(?,?,?,?,?,1)",
            params![key, "wetrakr", "trakt", "trakt", json!({"history":true,"progress":false,"ratings":false,"favourites":false}).to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO replicas(account,source,target,service,features,paused) VALUES(?,?,?,?,?,1)",
            params![key, "wetrakr", "mdblist", "mdblist", json!({"history":true,"progress":false,"ratings":false,"favourites":false}).to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO replicas(account,source,target,service,features,paused) VALUES(?,?,?,?,?,1)",
            params![key, "wetrakr", "simkl", "simkl", json!({"history":true,"progress":false,"ratings":false,"favourites":false}).to_string()],
        )
        .unwrap();
        let change = replica::Change {
            initial: true,
            kind: "series".into(),
            event: serde_json::from_value(
                json!({"id":"a","event":"played","at":100,"metaId":"tt1","season":2,"episode":3}),
            )
            .unwrap(),
        };
        db.execute(
            "INSERT INTO replica_items(target,item,stamp,value,payload,attempts,due,error) VALUES('trakt',?,100,'present',?,2,?,422)",
            params![change.key(), serde_json::to_string(&change).unwrap(), i64::MAX],
        )
        .unwrap();
        let mb = replica::Change {
            initial: true,
            kind: "series".into(),
            event: serde_json::from_value(
                json!({"id":"mb","event":"played","at":100,"metaId":"tt1","season":2,"episode":3}),
            )
            .unwrap(),
        };
        db.execute(
            "INSERT INTO replica_items(target,item,stamp,value,payload,attempts,due,error) VALUES('mdblist',?,100,'present',?,2,?,422)",
            params![mb.key(), serde_json::to_string(&mb).unwrap(), i64::MAX],
        )
        .unwrap();
        let sk = replica::Change {
            initial: true,
            kind: "series".into(),
            event: serde_json::from_value(
                json!({"id":"sk","event":"played","at":100,"metaId":"tt1","season":2,"episode":3}),
            )
            .unwrap(),
        };
        db.execute(
            "INSERT INTO replica_items(target,item,stamp,value,payload,attempts,due,error) VALUES('simkl',?,100,'present',?,2,?,422)",
            params![sk.key(), serde_json::to_string(&sk).unwrap(), i64::MAX],
        )
        .unwrap();
        manifest
    };
    app.replication
        .origins
        .lock()
        .await
        .insert("trakt".into(), target);
    app.replication
        .origins
        .lock()
        .await
        .insert("mdblist".into(), mdblist_origin);
    app.replication
        .origins
        .lock()
        .await
        .insert("simkl".into(), simkl_origin);
    let get = |url: &str| http.get(format!("{site}{url}")).header("cookie", &cookie);
    let post = |path: &str| {
        http.post(format!("{site}{path}"))
            .header("origin", BASE)
            .header("cookie", &cookie)
    };
    let html = get("/replicas/remap?service=trakt")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("Origen (2020)")
            && html.contains("Temporada 2")
            && html.contains("Episodio 3")
            && html.contains("1 episodio rechazado")
            && html.contains("Elegir ficha")
            && html.contains("Arreglar rechazados")
    );
    let html = get("/replicas/remap?service=trakt&source=tt1&kind=series&season=2&q=Destino")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("Destino")
            && html.contains("2024")
            && html.contains("name=\"target_meta\" value=\"tmdb:99\"")
            && html.contains("1 resultado en Trakt")
            && !html.contains("Sin ids")
    );
    let chosen = post("/replicas/remap")
        .form(&[
            ("service", "trakt"),
            ("action", "choose"),
            ("source", "tt1"),
            ("kind", "series"),
            ("season", "2"),
            ("target_meta", "tmdb:99"),
            ("target_trakt", "999"),
            ("target_title", "Destino"),
            ("target_year", "2024"),
            ("q", "Destino"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(chosen.status(), 200);
    let html = chosen.text().await.unwrap();
    assert!(
        html.contains("¿Es la ficha correcta?")
            && html.contains("Destino (2024)")
            && html.contains("Guardar y reintentar")
            && html.contains("name=\"target_season\" value=\"1\"")
            && html.contains("Temporada 1 · 2 episodios")
    );
    let saved = post("/replicas/remap")
        .form(&[
            ("service", "trakt"),
            ("action", "save"),
            ("source", "tt1"),
            ("kind", "series"),
            ("season", "2"),
            ("target_meta", "tmdb:99"),
            ("target_season", "1"),
            ("target_title", "Destino"),
            ("target_year", "2024"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 303);
    assert_eq!(
        saved.headers().get("location").unwrap(),
        "/replicas/remap?service=trakt&saved=1"
    );
    {
        let db = app.db.lock().await;
        let mapping: (String, i64, String, i64) = db
            .query_row(
                "SELECT target_meta,target_season,target_title,target_year FROM replica_mappings",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(mapping, ("tmdb:99".into(), 1, "Destino".into(), 2024));
        let (due, error): (i64, Option<u16>) = db
            .query_row("SELECT due,error FROM replica_items", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(due, 0);
        assert!(error.is_none());
        let activity: String = db
            .query_row(
                "SELECT detail FROM activity WHERE account=? AND provider='trakt'",
                [&digest(&manifest)],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(activity, "Correspondencia guardada · reintento programado");
    }
    let html = get("/replicas/remap?service=trakt&saved=1")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("Correspondencia guardada"));
    app.db
        .lock()
        .await
        .execute("UPDATE replica_items SET due=?,error=422", [i64::MAX])
        .unwrap();
    let html = get("/replicas/remap?service=trakt")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(html.contains("Destino (2024)"));
    let removed = post("/replicas/remap")
        .form(&[
            ("service", "trakt"),
            ("action", "remove"),
            ("source", "tt1"),
            ("kind", "series"),
            ("season", "2"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 303);
    assert_eq!(
        app.db
            .lock()
            .await
            .query_row("SELECT count(*) FROM replica_mappings", [], |r| r
                .get::<_, usize>(0))
            .unwrap(),
        0
    );
    let html = get("/replicas/remap?service=mdblist")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("Origen (2020)")
            && html.contains("Temporada 2")
            && html.contains("Réplica de MDBList")
            && html.contains("Elegir ficha")
            && html.contains("/poster?kind=series")
            && html.contains("tmdb=42")
    );
    let html = get("/replicas/remap?service=mdblist&source=tt1&kind=series&season=2&q=Destino")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("Destino")
            && html.contains("2024")
            && html.contains("name=\"target_meta\" value=\"tmdb:99\"")
            && html.contains("2 resultados en MDBList")
            && html.contains("/poster?kind=series")
            && html.contains("tmdb=99")
    );
    let chosen = post("/replicas/remap")
        .form(&[
            ("service", "mdblist"),
            ("action", "choose"),
            ("source", "tt1"),
            ("kind", "series"),
            ("season", "2"),
            ("target_meta", "tmdb:99"),
            ("target_trakt", "0"),
            ("target_title", "Destino"),
            ("target_year", "2024"),
            ("q", "Destino"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(chosen.status(), 200);
    let html = chosen.text().await.unwrap();
    assert!(
        html.contains("¿Es la ficha correcta?")
            && html.contains("Destino (2024)")
            && html.contains("Temporada en Destino")
            && html.contains("inputmode=\"numeric\"")
            && html.contains("Si la ficha de destino solo tiene una temporada, elige 1.")
    );
    let saved = post("/replicas/remap")
        .form(&[
            ("service", "mdblist"),
            ("action", "save"),
            ("source", "tt1"),
            ("kind", "series"),
            ("season", "2"),
            ("target_meta", "tmdb:99"),
            ("target_season", "1"),
            ("target_title", "Destino"),
            ("target_year", "2024"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 303);
    let db = app.db.lock().await;
    let mapping: (String, i64) = db
        .query_row(
            "SELECT target_meta,target_season FROM replica_mappings WHERE target='mdblist'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(mapping, ("tmdb:99".into(), 1));
    let (due, error): (i64, Option<u16>) = db
        .query_row(
            "SELECT due,error FROM replica_items WHERE target='mdblist'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(due, 0);
    assert!(error.is_none());
    drop(db);
    let dashboard = get("/").send().await.unwrap().text().await.unwrap();
    assert!(dashboard.contains("href=\"/replicas/remap?service=simkl\""));
    let html = get("/replicas/remap?service=simkl")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("Origen (2020)")
            && html.contains("Temporada 2")
            && html.contains("Réplica de Simkl")
            && html.contains("Elegir ficha")
            && html.contains("/art?url=")
    );
    let html = get("/replicas/remap?service=simkl&source=tt1&kind=series&season=2&q=Destino")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("Destino")
            && html.contains("2024")
            && html.contains("name=\"target_meta\" value=\"simkl:123\"")
            && html.contains("1 resultado en Simkl")
            && html.contains("/art?url=")
            && !html.contains("Peli")
    );
    let chosen = post("/replicas/remap")
        .form(&[
            ("service", "simkl"),
            ("action", "choose"),
            ("source", "tt1"),
            ("kind", "series"),
            ("season", "2"),
            ("target_meta", "simkl:123"),
            ("target_trakt", "0"),
            ("target_title", "Destino"),
            ("target_year", "2024"),
            ("q", "Destino"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(chosen.status(), 200);
    let html = chosen.text().await.unwrap();
    assert!(
        html.contains("¿Es la ficha correcta?")
            && html.contains("Destino (2024)")
            && html.contains("Temporada en Destino")
            && html.contains("inputmode=\"numeric\"")
    );
    let saved = post("/replicas/remap")
        .form(&[
            ("service", "simkl"),
            ("action", "save"),
            ("source", "tt1"),
            ("kind", "series"),
            ("season", "2"),
            ("target_meta", "simkl:123"),
            ("target_season", "1"),
            ("target_title", "Destino"),
            ("target_year", "2024"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 303);
    let db = app.db.lock().await;
    let mapping: (String, i64) = db
        .query_row(
            "SELECT target_meta,target_season FROM replica_mappings WHERE target='simkl'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(mapping, ("simkl:123".into(), 1));
    let (due, error): (i64, Option<u16>) = db
        .query_row(
            "SELECT due,error FROM replica_items WHERE target='simkl'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(due, 0);
    assert!(error.is_none());
    drop(db);
    {
        let db = app.db.lock().await;
        let extra = replica::Change {
            initial: true,
            kind: "series".into(),
            event: serde_json::from_value(
                json!({"id":"extra","event":"played","at":100,"metaId":"tt1","season":3,"episode":1}),
            )
            .unwrap(),
        };
        db.execute(
            "INSERT INTO replica_items(target,item,stamp,value,payload,attempts,due,error) VALUES('simkl','extra',0,'present',?,2,?,422)",
            params![serde_json::to_string(&extra).unwrap(), i64::MAX],
        )
        .unwrap();
    }
    let discarded = post("/replicas/remap")
        .form(&[
            ("service", "simkl"),
            ("action", "discard"),
            ("source", "tt1"),
            ("kind", "series"),
            ("season", "3"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(discarded.status(), 303);
    assert_eq!(
        discarded.headers().get("location").unwrap(),
        "/replicas/remap?service=simkl&discarded=1"
    );
    {
        let db = app.db.lock().await;
        let (extra, kept): (usize, usize) = db
            .query_row(
                "SELECT sum(item='extra' AND payload IS NOT NULL),sum(item<>'extra' AND payload IS NOT NULL) FROM replica_items WHERE target='simkl'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(extra, 0);
        assert_eq!(kept, 1);
    }
    assert_eq!(
        get("/art?url=https%3A%2F%2Fexample.com%2Fa.png")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        get("/poster?kind=series&tmdb=0")
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
}

#[tokio::test]
async fn provider_cooldown_is_shown_as_wait_not_http_error() {
    let app = App::<Remote>::new(Connection::open_in_memory().unwrap()).unwrap();
    let db = app.db.lock().await;
    db.execute(
        "INSERT INTO replicas(account,source,target,service,features,cooldown) VALUES('a','src','simkl','simkl',?,unixepoch()+3600)",
        [json!({"history":true,"progress":false,"ratings":false,"favourites":false}).to_string()],
    )
    .unwrap();
    let status = replicas::status(
        &db,
        "simkl",
        Features {
            history: true,
            progress: false,
            ratings: false,
            favourites: false,
        },
    )
    .unwrap();
    assert!(status.label.contains("Réplica en espera"));
    assert!(status.label.contains("reintento en"));
    assert!(!status.label.contains("límite de"));
    assert!(!status.label.contains("HTTP 429"));
    db.execute(
        "INSERT INTO replica_items(target,item,stamp,value,payload,due,error) VALUES('simkl','x',0,'present','{}',0,429)",
        [],
    )
    .unwrap();
    let status = replicas::status(
        &db,
        "simkl",
        Features {
            history: true,
            progress: false,
            ratings: false,
            favourites: false,
        },
    )
    .unwrap();
    assert!(status.label.contains("límite de Simkl"));
}

#[tokio::test]
async fn queued_edits_survive_restart_and_unsafe_removals_cancel_older_jobs() {
    let app = App::<Remote>::new(Connection::open_in_memory().unwrap()).unwrap();
    let db = Arc::try_unwrap(app).ok().unwrap().db.into_inner();
    db.execute(
        "INSERT INTO users VALUES('name','owner','manifest',NULL)",
        [],
    )
    .unwrap();
    connect(&db);
    for target in ["simkl", "mdblist"] {
        active(&db, "account", target);
    }
    let send =
        |name, at| replica::push(&db, "account", "trakt", "movie", &event(name, at)).unwrap();
    send("watchlisted", 200);
    send("unwatchlisted", 100);
    assert_eq!(pending(&db, "simkl"), 1);
    send("unwatchlisted", 300);
    assert_eq!(pending(&db, "simkl"), 0);
    let reopened = App::<Remote>::new(db).unwrap();
    let db = reopened.db.lock().await;
    let payload: String = db
        .query_row(
            "SELECT payload FROM replica_items WHERE target='mdblist'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<replica::Change>(&payload)
            .unwrap()
            .event
            .event,
        "unwatchlisted"
    );
    db.execute("UPDATE active_trackers SET service='mdblist'", [])
        .unwrap();
    for table in ["replicas", "replica_items"] {
        assert_eq!(
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            0
        );
    }
}

#[test]
fn full_history_uses_episode_coordinates_and_excludes_stale_progress() {
    let s = Snapshot {
        watched: Some(json!({"movies":["tt1"],"episodes":["tmdb:32:2:5"]})),
        items: vec![
            json!({"metaId":"tt1","type":"movie","played":true,"at":123}),
            json!({"metaId":"tt1","type":"movie","progressPercent":22,"at":100}),
            json!({"metaId":"tt2","type":"movie","progressPercent":25,"at":140}),
        ],
        ..Default::default()
    };
    let data = replica::library(&s);
    assert_eq!(data.len(), 3);
    let ep = data.values().find(|v| v.kind == "series").unwrap();
    assert_eq!(ep.event.meta_id, "tmdb:32");
    assert_eq!((ep.event.season, ep.event.episode), (Some(2), Some(5)));
    let resume = data.values().find(|v| v.field() == "progress").unwrap();
    assert_eq!(resume.value(), "25.0 %");
}
