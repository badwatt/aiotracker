use super::*;
use axum::{
    body::Bytes,
    http::{HeaderMap, Uri},
    response::IntoResponse,
    routing::any,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[tokio::test]
async fn trakt_unplayed_episode_removes_the_show_episode() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let log = writes.clone();
    let stub = Router::new().fallback(any(move |uri: Uri, bytes: Bytes| {
        let log = log.clone();
        async move {
            assert_eq!(uri.path(), "/sync/history/remove");
            log.lock().await.push(serde_json::from_slice::<Value>(&bytes).unwrap());
            Ok::<_, StatusCode>(Json(json!({"deleted":{"movies":0,"episodes":1},"not_found":{"movies":[],"episodes":[]}})))
        }
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service: Trakt,
        client_id: "client".into(),
        token: "secret".into(),
        features: Features {
            history: true,
            progress: true,
            favourites: true,
            ratings: true,
        },
    })
    .unwrap();
    remote.test_origin(&format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let event: Event = serde_json::from_value(json!({
        "id": "unplayed-episode",
        "event": "unplayed",
        "at": 123,
        "metaId": "tt456",
        "videoId": "tt456:2:7",
        "season": 2,
        "episode": 7,
        "ids": {"imdb":"tt456","tmdb":456,"tvdb":789}
    }))
    .unwrap();
    remote.send("series", &event).await.unwrap();
    let requests = writes.lock().await;
    assert_eq!(requests.len(), 1);
    let show = &requests[0]["shows"][0];
    assert_eq!(show["ids"]["imdb"], "tt456");
    assert_eq!(show["seasons"][0]["number"], 2);
    assert_eq!(show["seasons"][0]["episodes"][0]["number"], 7);
    assert!(show.get("watched_at").is_none());
    server.abort();
}

#[tokio::test]
async fn trakt_unplayed_missing_history_is_idempotent() {
    let stub = Router::new().fallback(any(|_: Uri, _: Bytes| async {
        Ok::<_, StatusCode>(Json(json!({
            "deleted":{"movies":0,"episodes":0},
            "not_found":{"episodes":[],"movies":[],"seasons":[{"ids":{"imdb":"tt10231312","tmdb":97727},"seasons":[{"episodes":[{"number":1}],"number":2}]}],"shows":[],"users":[]}
        })))
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service: Trakt,
        client_id: "client".into(),
        token: "secret".into(),
        features: Features {
            history: true,
            progress: false,
            favourites: false,
            ratings: false,
        },
    })
    .unwrap();
    remote.test_origin(&format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let event: Event = serde_json::from_value(json!({
        "id":"unplayed-missing","event":"unplayed","at":123,"metaId":"tt10231312","videoId":"tt10231312:2:1","season":2,"episode":1,"ids":{"imdb":"tt10231312"}
    }))
    .unwrap();
    remote.send("series", &event).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn trakt_low_progress_scrobble_is_ignored() {
    let mut remote = Remote::new(Config {
        service: Trakt,
        client_id: "client".into(),
        token: "secret".into(),
        features: Features {
            history: true,
            progress: true,
            favourites: false,
            ratings: false,
        },
    })
    .unwrap();
    // No server listens here: reaching the network would fail the assertion.
    remote.test_origin("http://127.0.0.1:1");
    let event: Event = serde_json::from_value(json!({
        "id":"stop-at-zero","event":"stop","at":123,"metaId":"tt0064042","videoId":"tt0064042","positionMs":17,"durationMs":5400000,"played":false
    }))
    .unwrap();
    remote.send("movie", &event).await.unwrap();
}

#[tokio::test]
async fn write_errors_are_classified_and_tmdb_only_ids_are_numeric() {
    let step = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = step.clone();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let log = bodies.clone();
    let stub = Router::new().fallback(any(move |_: Uri, bytes: Bytes| {
        let count = count.clone();
        let log = log.clone();
        async move {
            log.lock().await.push(serde_json::from_slice::<Value>(&bytes).unwrap());
            match count.fetch_add(1, Ordering::SeqCst) {
                0 => Ok::<_, StatusCode>(Json(json!({"added":{"episodes":0,"movies":0},"not_found":{"episodes":[{"ids":{"tmdb":1}}],"movies":[]}}))),
                1 => Err(StatusCode::SERVICE_UNAVAILABLE),
                2 => Err(StatusCode::TOO_MANY_REQUESTS),
                3 => Err(StatusCode::BAD_REQUEST),
                _ => Ok(Json(json!({"added":{"episodes":1,"movies":0},"not_found":{"episodes":[],"movies":[]}}))),
            }
        }
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service: Trakt,
        client_id: "client".into(),
        token: "secret".into(),
        features: Features {
            history: true,
            progress: false,
            favourites: false,
            ratings: false,
        },
    })
    .unwrap();
    remote.test_origin(&format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let event: Event = serde_json::from_value(json!({
        "id":"played-tmdb","event":"played","at":1798319313,"metaId":"tmdb:107113","videoId":"tmdb:107113:1:1","season":1,"episode":1,"ids":{"tmdb":"107113"}
    }))
    .unwrap();
    assert_eq!(
        remote.send("series", &event).await.unwrap_err(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(remote.send("series", &event).await.unwrap_err(), UP);
    assert_eq!(
        remote.send("series", &event).await.unwrap_err(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        remote.send("series", &event).await.unwrap_err(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    remote.send("series", &event).await.unwrap();
    let requests = bodies.lock().await;
    let show = &requests[4]["shows"][0];
    assert_eq!(show["ids"]["tmdb"], 107113);
    assert!(show["ids"]["tmdb"].is_u64());
    assert_eq!(show["seasons"][0]["episodes"][0]["number"], 1);
    server.abort();
}

#[tokio::test]
async fn simkl_distinguishes_write_lock_throttle_and_daily_quota() {
    let step = Arc::new(AtomicUsize::new(0));
    let count = step.clone();
    let stub = Router::new().fallback(any(move |_: Uri, _: Bytes| {
        let count = count.clone();
        async move {
            match count.fetch_add(1, Ordering::SeqCst) {
                0 => (StatusCode::BAD_REQUEST, Json(json!({"error":"RATE_LIMIT"}))).into_response(),
                1 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "8386")],
                    Json(json!({"error":"rate_limit"})),
                )
                    .into_response(),
                2 => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "3600")],
                    Json(json!({"error":"user_limit_exceeded"})),
                )
                    .into_response(),
                _ => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"wrong_parameter"})),
                )
                    .into_response(),
            }
        }
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service: Simkl,
        client_id: "client".into(),
        token: "secret".into(),
        features: Features {
            history: true,
            progress: false,
            favourites: false,
            ratings: false,
        },
    })
    .unwrap();
    remote.test_origin(&format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let event: Event = serde_json::from_value(json!({
        "id":"played","event":"played","at":123,"metaId":"tt1","videoId":"tt1:1:1","season":1,"episode":1
    }))
    .unwrap();
    assert_eq!(
        remote.send("series", &event).await.unwrap_err(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert!(remote.retry_delay().await <= 3);
    assert_eq!(
        remote.send("series", &event).await.unwrap_err(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert!(remote.retry_delay().await <= 3);
    assert_eq!(
        remote.send("series", &event).await.unwrap_err(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert!((3599..=3601).contains(&remote.retry_delay().await));
    assert_eq!(
        remote.send("series", &event).await.unwrap_err(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    server.abort();
}

#[tokio::test]
async fn simkl_catalog_search_and_mapping_ids() {
    let stub = Router::new().fallback(any(|uri: Uri| async move {
        match uri.path() {
            "/search/id" => {
                let query = uri.query().unwrap_or_default();
                if query.contains("tmdb=") {
                    if query.contains("type=show") {
                        Json(json!([
                            {"type":"tv","title":"Origen","year":2022,"poster":"20/abc","ids":{"simkl":2}}
                        ]))
                    } else {
                        Json(json!([
                            {"type":"movie","title":"Película","year":2020,"ids":{"simkl":1}}
                        ]))
                    }
                } else {
                    Json(json!([
                        {"type":"movie","title":"Película","year":2020,"ids":{"simkl":1}},
                        {"type":"tv","title":"Origen","year":2022,"ids":{"simkl":2}}
                    ]))
                }
            }
            "/search/all" | "/search/movie" => Json(json!([
                {"title":"Peli","year":2021,"endpoint_type":"movies","ids":{"simkl_id":10}},
                {"title":"Destino","year":2024,"endpoint_type":"tv","poster":"21/xyz","ids":{"simkl_id":20,"slug":"destino","tmdb":"42"}},
                {"title":"Anime","year":2023,"endpoint_type":"anime","ids":{"simkl_id":30,"slug":"anime"}}
            ])),
            path => panic!("unexpected request {path}"),
        }
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service: Simkl,
        client_id: "client".into(),
        token: "secret".into(),
        features: Features {
            history: true,
            progress: false,
            favourites: false,
            ratings: false,
        },
    })
    .unwrap();
    remote.test_origin(&format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let origin = remote.match_meta("series", "tt1").await.unwrap().unwrap();
    assert_eq!((origin.title.as_str(), origin.year), ("Origen", 2022));
    let tmdb_show = remote
        .match_meta("series", "tmdb:123")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tmdb_show.title, "Origen");
    assert_eq!(
        tmdb_show.poster.as_deref(),
        Some("https://simkl.in/posters/20/abc_m.webp")
    );
    let movie = remote.match_meta("movie", "tt1").await.unwrap().unwrap();
    assert_eq!((movie.title.as_str(), movie.year), ("Película", 2020));
    let series = remote.match_search("series", "Destino").await.unwrap();
    assert_eq!(series.len(), 2);
    assert_eq!(
        (series[0].title.as_str(), series[0].meta.as_str()),
        ("Destino", "simkl:20")
    );
    assert_eq!(
        (series[1].title.as_str(), series[1].meta.as_str()),
        ("Anime", "simkl:30")
    );
    assert_eq!(
        series[0].poster.as_deref(),
        Some("https://simkl.in/posters/21/xyz_m.webp")
    );
    assert_eq!(series[0].tmdb, Some(42));
    let movies = remote.match_search("movie", "Destino").await.unwrap();
    assert_eq!(movies.len(), 1);
    assert_eq!(movies[0].meta, "simkl:10");
    let event: Event =
        serde_json::from_value(json!({"id":"a","event":"played","at":123,"metaId":"simkl:20"}))
            .unwrap();
    assert_eq!(identifiers(&event).unwrap(), json!({"simkl":20}));
    server.abort();
}

#[tokio::test]
async fn mdblist_playback_accepts_string_progress() {
    let stub = Router::new().fallback(any(|uri: Uri| async move {
        match uri.path() {
            "/sync/last_activities" => Json(json!({})),
            "/sync/playback" => Json(json!([{
                "type":"episode",
                "show":{"ids":{"imdb":"tt1"}},
                "episode":{"season":1,"number":2},
                "progress":"17.60",
                "runtime":42,
                "paused_at":"2025-01-01T00:00:00Z"
            }])),
            path => panic!("unexpected request {path}"),
        }
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service: Mdblist,
        client_id: String::new(),
        token: "secret".into(),
        features: Features {
            history: false,
            progress: true,
            favourites: false,
            ratings: false,
        },
    })
    .unwrap();
    remote.test_origin(&format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let snapshot = remote.read().await.unwrap();
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0]["progressPercent"], 17.6);
    assert_eq!(snapshot.items[0]["videoId"], "tt1:1:2");
    assert_eq!(snapshot.items[0]["durationMs"], 42 * 60 * 1000);
    server.abort();
}

#[tokio::test]
async fn mdblist_scrobble_progress_is_rounded_to_two_decimals() {
    let body = Arc::new(Mutex::new(None));
    let log = body.clone();
    let stub = Router::new().fallback(any(move |uri: Uri, bytes: Bytes| {
        let log = log.clone();
        async move {
            assert_eq!(uri.path(), "/scrobble/pause");
            *log.lock().await = Some(serde_json::from_slice::<Value>(&bytes).unwrap());
            StatusCode::NO_CONTENT
        }
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service: Mdblist,
        client_id: String::new(),
        token: "secret".into(),
        features: Features {
            history: false,
            progress: true,
            favourites: false,
            ratings: false,
        },
    })
    .unwrap();
    remote.test_origin(&format!("http://{}", socket.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
    let event: Event = serde_json::from_value(json!({
        "id":"stop","event":"stop","at":123,"metaId":"tt0062622","positionMs":698522,"durationMs":8931798,"played":false
    }))
    .unwrap();
    remote.send("movie", &event).await.unwrap();
    let body = body.lock().await.clone().unwrap();
    assert_eq!(body["progress"], json!(7.82));
    assert_eq!(body["progress"].to_string(), "7.82");
    server.abort();
}

#[tokio::test]
async fn providers_round_trip_and_fail_closed() {
    for service in [Trakt, Wetrakr, Simkl, Mdblist] {
        let mut remote = Remote::new(Config {
            service,
            client_id: "client".into(),
            token: "secret".into(),
            features: Features {
                history: true,
                progress: true,
                favourites: true,
                ratings: true,
            },
        })
        .unwrap();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let log = writes.clone();
        let fail = Arc::new(AtomicBool::new(false));
        let bad = fail.clone();
        let stub=Router::new().fallback(any(move |uri:Uri,headers:HeaderMap,bytes:Bytes|{
 let log=log.clone();let bad=bad.clone();async move{
 if service==Mdblist{assert!(uri.query().unwrap().contains("apikey=secret"))}else{assert_eq!(headers["authorization"],"Bearer secret");assert_eq!(headers[format!("{}-api-key",service.key())],"client");}
 let p=uri.path();if !bytes.is_empty(){log.lock().await.push((p.to_string(),serde_json::from_slice::<Value>(&bytes).unwrap()));return Ok(Json(json!({"not_found":{"movies":[]}})))}
 if bad.load(Ordering::SeqCst) && (p.contains("planning")||p.contains("watchlist")||p.contains("activities")){return Err(StatusCode::TOO_MANY_REQUESTS)}
 let movie=json!({"ids":{"imdb":"tt123","simkl":1}});let show=json!({"ids":{"imdb":"tt456","simkl":2}});let episodes=json!([{"number":2,"episodes":[{"number":7,"watched_at":"2025-01-01T00:00:00Z"}]}]);
 Ok(Json(match p{
 "/sync/activities"=>json!({"all":"v1"}),"/sync/last_activities"=>json!({"all":"v1","movies":{"all":"v1"},"shows":{"all":"v1"},"episodes":{"all":"v1"},"favorites":{"all":"v1"},"ratings":{"all":"v1"}}),"/sync/all-items"=>json!({"movies":[{"movie":movie,"status":"plantowatch","user_rating":8}],"shows":[{"show":show,"status":"watching","seasons":episodes}]}),
 "/sync/playback" if service==Simkl=>json!([{"movie":movie,"progress":35}]),
 "/movies/1"=>json!({"runtime":100}),
 "/sync/playback" if service==Trakt=>{assert!(uri.query().unwrap().contains("extended=full"));json!([{"movie":{"ids":movie["ids"],"runtime":100},"progress":35}])},
 "/sync/playback"=>json!([{"movie":movie,"progress":35,"runtime":100}]),"/sync/tracking/playing/movies"=>json!([{"ids":movie["ids"],"playback":{"progress_percent":35,"runtime_seconds":6000}}]),
 "/sync/watched/shows" if service==Trakt=>{let q=uri.query().unwrap();assert!(q.contains("extended=progress")&&q.contains("page=1")&&q.contains("limit=100"));json!([{"show":show,"seasons":episodes}])},
 "/sync/watchlist/movies/rank/asc" if service==Trakt=>{assert!(uri.query().unwrap().contains("extended=full"));json!([{"movie":movie,"listed_at":"2025-01-02T00:00:00Z"}])},
 "/sync/watchlist/shows/rank/asc" if service==Trakt=>json!([]),
 "/sync/watched/shows"=>json!([{"show":show,"seasons":episodes}]),"/sync/tracking/watched/episodes"=>json!([{"show":show,"season_number":2,"number":7,"watched_at":"2025-01-01T00:00:00Z"}]),"/sync/watched"=>json!({"movies":[],"episodes":[{"episode":{"season":2,"number":7,"show":show},"last_watched_at":"2025-01-01T00:00:00Z"}]}),
 "/sync/watchlist/movies"=>json!([{"movie":movie}]),"/sync/tracking/planning/movies"=>json!([movie]),"/watchlist/items"=>json!({"movies":[movie],"shows":[]}),
 "/sync/ratings/movies" if service==Wetrakr=>json!([{"ids":movie["ids"],"interactions":{"user":{"rating":{"rating":8}}}}]),"/sync/ratings/movies"=>json!([{"movie":movie,"rating":8}]),"/sync/ratings"=>json!({"movies":[{"movie":movie,"rating":8}]}),_=>json!([])}))
 }}));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        remote.base = format!("http://{}", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, stub).await.unwrap() });
        assert_eq!(remote.events().contains(&"unwatchlisted"), service != Simkl);
        let data = remote.read().await.unwrap();
        println!(
            "fixture {} {}",
            service.key(),
            serde_json::to_string(&data.clone().response(service.key(), None).unwrap()).unwrap()
        );
        assert_eq!(data.watched.unwrap()["episodes"][0], "tt456:2:7");
        assert_eq!(data.watchlist.unwrap()[0]["metaId"], "tt123");
        assert_eq!(data.ratings.unwrap()[0]["rating"], 8);
        assert!(data.items.iter().any(|r| r["progressPercent"] == 35.0
            && r["durationMs"] == 6000000
            && r["positionMs"] == 2100000));
        assert!(
            data.items
                .iter()
                .any(|r| r["played"] == true && r["at"] == 1735689600)
        );
        for name in ["watchlisted", "rated", "pause", "played"] {
            let series = name == "played";
            let event=serde_json::from_value(json!({"id":"a","event":name,"at":123,"metaId":if series{"tt456"}else{"tt123"},"season":series.then_some(2),"episode":series.then_some(7),"positionMs":35,"durationMs":100,"rating":8.0})).unwrap();
            remote
                .send(if series { "series" } else { "movie" }, &event)
                .await
                .unwrap()
        }
        let log = writes.lock().await;
        assert_eq!(
            log[0].0,
            match service {
                Trakt => "/sync/watchlist",
                Wetrakr => "/sync/tracking",
                Simkl => "/sync/add-to-list",
                Mdblist => "/watchlist/items/add",
            }
        );
        assert_eq!(log[1].1["movies"][0]["rating"].as_f64(), Some(8.));
        assert_eq!(log[2].1["progress"], 35.0);
        assert_eq!(
            log[3].1["shows"][0]["seasons"][0]["episodes"][0]["number"],
            7
        );
        drop(log);
        for name in ["unwatchlisted", "unrated", "unplayed"] {
            let event: Event =
                serde_json::from_value(json!({"id":"b","at":321,"event":name,"metaId":"tt123"}))
                    .unwrap();
            let result = remote.send("movie", &event).await;
            if service == Simkl && name != "unrated" {
                assert_eq!(result, Err(StatusCode::UNPROCESSABLE_ENTITY));
                continue;
            }
            result.unwrap();
            let entries = writes.lock().await;
            let (path, body) = entries.last().unwrap();
            assert!(path.ends_with("/remove") || path.ends_with("/remove/all"));
            assert_eq!(body["movies"][0]["ids"]["imdb"], "tt123");
        }
        fail.store(true, Ordering::SeqCst);
        let failed = remote.read().await;
        assert!(
            matches!(failed, Err(StatusCode::TOO_MANY_REQUESTS)),
            "never replay a pre-write snapshot on 429"
        );
        server.abort();
    }
}
