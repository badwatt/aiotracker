use super::*;
use axum::response::IntoResponse;
use axum::{http::Uri, routing::any};
use std::sync::atomic::{AtomicUsize, Ordering};

const WATCHLIST: Features = Features {
    history: false,
    progress: false,
    favourites: true,
    ratings: false,
};
async fn stub(service: Service, features: Features, router: Router) -> Remote {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service,
        features,
        client_id: "test".into(),
        token: "test".into(),
    })
    .unwrap();
    remote.test_origin(&format!("http://{}", socket.local_addr().unwrap()));
    tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
    remote
}

#[tokio::test]
async fn movie_history_and_resume_points_preserve_timestamps_and_skip_unplayed_episodes() {
    let router=Router::new().fallback(get(|uri:Uri| async move {
        Json(match uri.path(){
            "/sync/last_activities"=>json!({"all":"v1"}),
            "/sync/watched/movies"=>json!([{"movie":{"ids":{"imdb":"tt1"}},"watched_at":100}]),
            "/sync/watched/shows"=>json!([{"show":{"ids":{"imdb":"tt2"}},"seasons":[
                {"number":0},{"number":1,"episodes":[{"number":1,"plays":0},{"number":2,"watched":false},{"number":3,"watched_at":120}]}]}]),
            "/sync/playback"=>json!([{"movie":{"ids":{"imdb":"tt1"}},"progress":30,"paused_at":140}]),
            _=>panic!("unexpected route")
        })
    }));
    let remote = stub(
        Trakt,
        Features {
            history: true,
            progress: true,
            favourites: false,
            ratings: false,
        },
        router,
    )
    .await;
    let snapshot = remote
        .read()
        .await
        .unwrap()
        .response("trakt", None)
        .unwrap()
        .snapshot;
    assert_eq!(
        snapshot.watched.unwrap(),
        json!({"movies":["tt1"],"episodes":["tt2:1:3"]})
    );
    assert_eq!(snapshot.items.len(), 2);
    assert_eq!(snapshot.items[0]["at"], 140);
    assert_eq!(snapshot.items[0]["played"], false);
    assert_eq!(snapshot.items[1]["at"], 120);
}

#[tokio::test]
async fn mdblist_oauth_uses_bearer_only_and_follows_header_cursors() {
    let router = Router::new().fallback(get(
        |headers: axum::http::HeaderMap, Query(query): Query<HashMap<String, String>>| async move {
            assert_eq!(headers["authorization"], "Bearer access");
            assert!(!query.contains_key("apikey"));
            if query.contains_key("cursor") {
                (
                    [("x-next-cursor", "")],
                    Json(json!({"movies":[{"ids":{"imdb":"tt2"}}]})),
                )
            } else {
                (
                    [("x-next-cursor", "next")],
                    Json(
                        json!({"movies":[{"ids":{"imdb":"tt1"}}],"shows":[{"ids":{"imdb":"tt3"}}]}),
                    ),
                )
            }
        },
    ));
    let mut remote = stub(
        Mdblist,
        Features {
            history: true,
            favourites: false,
            ..WATCHLIST
        },
        router,
    )
    .await;
    remote.session = Some(oauth::Session {
        info: oauth::ClientInfo::new(Mdblist, "test".into(), String::new()),
        tokens: Arc::new(Mutex::new(oauth::Tokens {
            access: "access".into(),
            refresh: "refresh".into(),
            expires: u64::MAX,
        })),
        binding: "test".into(),
        app: std::sync::Weak::new(),
    });
    let data = remote.read().await.unwrap();
    assert_eq!(data.watched.unwrap()["movies"], json!(["tt1", "tt2"]));
}

#[tokio::test]
async fn wetrakr_nothing_to_remove_is_idempotent_but_real_errors_fail() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let log = captured.clone();
    let router = Router::new().fallback(post(move |uri: Uri, Json(body): Json<Value>| {
        let log = log.clone();
        async move {
            log.lock().await.push((uri.path().to_owned(), body));
            Json(json!({
                "notFound":{},
                "errored":{"episodes":[{"show":{"ids":{"imdb":"tt123"}},"season":2,"number":7,"status":"watched","error":"Nothing to remove"}]}
            }))
        }
    }));
    let remote = stub(
        Wetrakr,
        Features {
            history: true,
            progress: true,
            ..WATCHLIST
        },
        router,
    )
    .await;
    let event: Event = serde_json::from_value(json!({
        "id":"wt-nothing","event":"unplayed","at":123,"metaId":"tt123","videoId":"tt123:2:7","season":2,"episode":7,"ids":{"imdb":"tt123"}
    })).unwrap();
    remote.send("series", &event).await.unwrap();
    {
        let requests = captured.lock().await;
        assert_eq!(requests[0].0, "/sync/tracking/remove/all");
        let episode = &requests[0].1["shows"][0]["seasons"][0]["episodes"][0];
        assert_eq!(episode["number"], 7);
        assert_eq!(episode["status"], "watched");
    }
    let failing = Router::new().fallback(post(|| async {
        Json(json!({"errored":{"movies":[{"ids":{"imdb":"tt999"},"status":"watched","error":"Title unavailable"}]}}))
    }));
    let remote = stub(
        Wetrakr,
        Features {
            history: true,
            progress: true,
            ..WATCHLIST
        },
        failing,
    )
    .await;
    let movie: Event =
        serde_json::from_value(json!({"id":"wt-bad","event":"unplayed","at":123,"metaId":"tt999"}))
            .unwrap();
    assert_eq!(
        remote.send("movie", &movie).await,
        Err(StatusCode::UNPROCESSABLE_ENTITY)
    );
}

#[tokio::test]
async fn provider_snapshot_cache_reuses_data_and_invalidates_after_write() {
    let activity_reads = Arc::new(AtomicUsize::new(0));
    let list_reads = Arc::new(AtomicUsize::new(0));
    let activity = activity_reads.clone();
    let lists = list_reads.clone();
    let router = Router::new().fallback(any(move |method: axum::http::Method, uri: Uri| {
        let activity = activity.clone();
        let lists = lists.clone();
        async move {
            if method == axum::http::Method::GET {
                if uri.path() == "/sync/last_activities" {
                    activity.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"watchlisted_at":"v1"})).into_response()
                } else {
                    lists.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"movies":[{"ids":{"imdb":"tt1"}}],"shows":[]})).into_response()
                }
            } else {
                Json(json!({"added":{"movies":1}})).into_response()
            }
        }
    }));
    let remote = stub(Mdblist, WATCHLIST, router).await;
    let (first, second, third) = tokio::join!(remote.read(), remote.read(), remote.read());
    let first = first.unwrap();
    assert_eq!(second.unwrap().watchlist, first.watchlist);
    assert_eq!(third.unwrap().watchlist, first.watchlist);
    assert_eq!(first.watchlist.unwrap()[0]["metaId"], "tt1");
    assert_eq!(list_reads.load(Ordering::SeqCst), 1);
    assert_eq!(activity_reads.load(Ordering::SeqCst), 1);
    remote.read().await.unwrap();
    assert_eq!(
        list_reads.load(Ordering::SeqCst),
        1,
        "unchanged activities should reuse the cached snapshot"
    );
    assert_eq!(activity_reads.load(Ordering::SeqCst), 2);
    let event: Event = serde_json::from_value(json!({
        "id":"cache-write","event":"watchlisted","at":123,"metaId":"tt1","ids":{"imdb":"tt1"}
    }))
    .unwrap();
    remote.send("movie", &event).await.unwrap();
    remote.read().await.unwrap();
    assert_eq!(
        list_reads.load(Ordering::SeqCst),
        2,
        "write should invalidate the snapshot"
    );
    assert_eq!(activity_reads.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn playback_only_refresh_preserves_history_and_rechecks_unknown_changes() {
    let phase = Arc::new(AtomicUsize::new(0));
    let lists = Arc::new(AtomicUsize::new(0));
    let (version, calls) = (phase.clone(), lists.clone());
    let router = Router::new().fallback(get(move |uri: Uri| {
        let n = version.load(Ordering::SeqCst);
        let calls = calls.clone();
        async move {
            Json(match uri.path() {
                "/sync/last_activities" => json!({"all": n, "movies":{"paused_at":n,"other":n/2}}),
                "/sync/playback" => {
                    json!([{"movie":{"ids":{"imdb":"tt1"}},"progress":30+n,"paused_at":140+n}])
                }
                "/sync/watched/movies" => {
                    calls.fetch_add(1, Ordering::SeqCst);
                    json!([{"movie":{"ids":{"imdb":"tt2"}},"watched_at":100}])
                }
                "/sync/watched/shows" => json!([]),
                _ => panic!("unexpected path"),
            })
        }
    }));
    let remote = stub(
        Trakt,
        Features {
            history: true,
            progress: true,
            favourites: false,
            ..WATCHLIST
        },
        router,
    )
    .await;
    for n in 0..3 {
        phase.store(n, Ordering::SeqCst);
        let snapshot = remote.read().await.unwrap();
        assert_eq!(snapshot.items.len(), 2);
        assert_eq!(snapshot.items[0]["at"], 140 + n);
        assert_eq!(snapshot.items[1]["videoId"], "tt2");
        assert_eq!(lists.load(Ordering::SeqCst), 1 + n / 2);
    }
}

#[tokio::test]
async fn pause_during_pull_cannot_republish_old_progress() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (begin, finish) = (started.clone(), release.clone());
    let router = Router::new().fallback(any(move |uri: Uri| {
        let (count, begin, finish) = (count.clone(), begin.clone(), finish.clone());
        async move {
            match uri.path() {
                "/sync/last_activities" => Json(json!({"all":"same-second"})),
                "/scrobble/pause" => Json(json!({})),
                "/sync/playback" => {
                    if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        begin.notify_one();
                        finish.notified().await;
                    }
                    Json(json!([]))
                }
                _ => panic!("unexpected path"),
            }
        }
    }));
    let remote = Arc::new(
        stub(
            Trakt,
            Features {
                progress: true,
                favourites: false,
                ..WATCHLIST
            },
            router,
        )
        .await,
    );
    let reader = remote.clone();
    let first = tokio::spawn(async move { reader.read().await });
    started.notified().await;
    let event = serde_json::from_value(
        json!({"id":"a","event":"pause","at":123,"metaId":"tt1","positionMs":5,"durationMs":10}),
    )
    .unwrap();
    remote.send("movie", &event).await.unwrap();
    release.notify_one();
    first.await.unwrap().unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "return only post-write data"
    );
    remote.read().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn wetrakr_overlaps_history_with_other_lists_without_publishing_partial_reads() {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let router = Router::new().fallback(get(move |uri: Uri| {
        let barrier = barrier.clone();
        let fail = fail.clone();
        let counter = counter.clone();
        async move {
            match uri.path() {
                "/sync/last_activities" => return Ok(Json(json!({"all":"v1"}))),
                "/sync/tracking/watched/movies" | "/sync/tracking/planning/movies" => {
                    barrier.wait().await;
                }
                "/sync/tracking/planning/shows" if fail.swap(false, Ordering::SeqCst) => {
                    return Err(StatusCode::BAD_GATEWAY);
                }
                _ => {}
            }
            if uri.path().ends_with("/movies") {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Json(json!([])))
        }
    }));
    let remote = stub(
        Wetrakr,
        Features {
            history: true,
            ..WATCHLIST
        },
        router,
    )
    .await;
    let read = || tokio::time::timeout(Duration::from_secs(2), remote.read());
    assert!(matches!(read().await.expect("lists must overlap"), Err(UP)));
    assert!(remote.wetrakr_cache.lock().await.is_none());
    let complete = read().await.unwrap().unwrap();
    assert!(complete.watched.is_some() && complete.watchlist.is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn wetrakr_incremental_cache_skips_unchanged_lists_and_serves_cache_on_429() {
    let phase = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let phase_router = phase.clone();
    let calls_router = calls.clone();
    let router = Router::new().fallback(get(move |uri: Uri| {
        let phase = phase_router.clone();
        let calls = calls_router.clone();
        async move {
            let path = uri.path().to_owned();
            calls.lock().await.push(path.clone());
            if path == "/sync/last_activities" {
                return match phase.load(Ordering::SeqCst) {
                    0 | 1 => Json(json!({
                        "all": "v1",
                        "favorites": {"all": if phase.load(Ordering::SeqCst) == 0 { "v1" } else { "v2" }}
                    }))
                    .into_response(),
                    _ => {
                        let mut response = StatusCode::TOO_MANY_REQUESTS.into_response();
                        response.headers_mut().insert(
                            axum::http::header::RETRY_AFTER,
                            axum::http::HeaderValue::from_static("2"),
                        );
                        response
                    }
                };
            }
            if path == "/sync/tracking/planning/movies" {
                return Json(json!([{
                    "movie": {"ids": {"imdb": "tt1"}},
                    "listed_at": 1735689600
                }]))
                .into_response();
            }
            Json(json!([])).into_response()
        }
    }));
    let remote = stub(Wetrakr, WATCHLIST, router.clone()).await;
    let first = remote.read().await.unwrap();
    assert_eq!(first.watchlist.unwrap()[0]["metaId"], "tt1");
    {
        let logged = calls.lock().await;
        assert_eq!(logged.len(), 3);
        assert_eq!(logged[0], "/sync/last_activities");
        assert!(logged.contains(&"/sync/tracking/planning/movies".to_string()));
        assert!(logged.contains(&"/sync/tracking/planning/shows".to_string()));
    }
    calls.lock().await.clear();
    remote.read().await.unwrap();
    assert_eq!(
        *calls.lock().await,
        vec!["/sync/last_activities".to_string()],
        "unchanged activities should reuse the cached snapshot"
    );
    phase.store(1, Ordering::SeqCst);
    calls.lock().await.clear();
    remote.read().await.unwrap();
    {
        let logged = calls.lock().await;
        assert_eq!(logged.len(), 3, "only the changed watchlist should refresh");
        assert!(logged.contains(&"/sync/last_activities".to_string()));
    }
    phase.store(2, Ordering::SeqCst);
    calls.lock().await.clear();
    let cached = remote.read().await.unwrap();
    assert_eq!(cached.watchlist.unwrap()[0]["metaId"], "tt1");
    assert_eq!(
        *calls.lock().await,
        vec!["/sync/last_activities".to_string()],
        "429 should fall back to the cached snapshot"
    );
    calls.lock().await.clear();
    remote.read().await.unwrap();
    assert!(
        calls.lock().await.is_empty(),
        "cooldown should skip further requests"
    );
}

#[tokio::test]
async fn cursor_cycles_stop_before_repeating_a_page() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let router = Router::new().fallback(get(move |uri: Uri| {
        let counter = counter.clone();
        async move {
            if uri.path() == "/sync/last_activities" {
                return Ok(Json(json!({"all":"v1"})));
            }
            let n = counter.fetch_add(1, Ordering::Relaxed);
            if n > 3 {
                return Err(StatusCode::TOO_MANY_REQUESTS);
            }
            Ok(Json(
                json!({"movies":[],"next_cursor":if n.is_multiple_of(2) {"A"} else {"B"}}),
            ))
        }
    }));
    let remote = stub(Mdblist, WATCHLIST, router).await;
    assert!(matches!(remote.read().await, Err(UP)));
    assert_eq!(calls.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn pagination_preserves_cursor_encoding_and_missing_ids_do_not_drop_valid_rows() {
    let router=Router::new().fallback(get(|uri:Uri,Query(q):Query<HashMap<String,String>>|async move {
        if uri.path()=="/sync/last_activities" { return Json(json!({"all":"v1"})); }
        assert_eq!(q["limit"],"1000");
        if let Some(cursor)=q.get("cursor") {
            assert_eq!(cursor,"a+b&c=");
            Json(json!({"shows":[{"ids":{"tvdb":"22"}},{"ids":{"simkl":23}}]}))
        }else{
            Json(json!({"movies":[{"ids":{"tmdb":21},"date_added":123}],"pagination":{"next_cursor":"a+b&c="}}))
        }
    }));
    let remote = stub(Mdblist, WATCHLIST, router).await;
    let data = remote.read().await.unwrap().watchlist.unwrap();
    assert_eq!(
        data,
        json!([{"metaId":"tmdb:21","type":"movie","at":123},{"metaId":"tvdb:22","type":"series"}])
            .as_array()
            .unwrap()
            .as_slice()
    );
}

#[tokio::test]
async fn inconsistent_page_counts_never_publish_partial_history() {
    for count in ["-1", "invalid", "1001", "3"] {
        let router = Router::new().fallback(get(
            move |Query(q): Query<HashMap<String, String>>| async move {
                let count = if q["page"] == "1" { count } else { "1" };
                (
                    [("x-pagination-page-count", count)],
                    Json(json!([{"movie":{"ids":{"imdb":"tt1"}}}])),
                )
            },
        ));
        let remote = stub(Trakt, WATCHLIST, router).await;
        assert!(
            matches!(remote.read().await, Err(UP)),
            "accepted count {count}"
        );
    }
}

#[tokio::test]
async fn numbered_pages_and_nested_season_ratings_are_merged() {
    let router=Router::new().fallback(get(|uri:Uri,Query(q):Query<HashMap<String,String>>|async move {
        if uri.path()=="/sync/last_activities" { return ([("x-pagination-page-count","1")],Json(json!({"all":"v1"}))); }
        let page=&q["page"];
        let rows=if uri.path().ends_with("/seasons"){
            json!([{"season":{"number":page.parse::<u32>().unwrap(),"show":{"ids":{"imdb":"tt123"}}},"rating_precise":7.5,"rated_at":123}])
        }else{json!([])};
        ([("x-pagination-page-count","2")],Json(rows))
    }));
    let remote = stub(
        Trakt,
        Features {
            ratings: true,
            favourites: false,
            ..WATCHLIST
        },
        router,
    )
    .await;
    let rows = remote.read().await.unwrap().ratings.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[1],
        json!({"type":"series","season":2,"metaId":"tt123","rating":7.5,"at":123})
    );
}

#[tokio::test]
async fn upstream_timeouts_are_retryable_while_item_rejections_are_permanent() {
    for (status, expected) in [
        (401, 401),
        (403, 403),
        (408, 502),
        (422, 422),
        (429, 429),
        (504, 502),
        (302, 502),
    ] {
        let router =
            Router::new().fallback(any(
                move || async move { StatusCode::from_u16(status).unwrap() },
            ));
        let remote = stub(Trakt, WATCHLIST, router).await;
        assert_eq!(
            remote
                .write("/sync/watchlist", json!({}))
                .await
                .unwrap_err()
                .as_u16(),
            expected
        );
    }
    for (body, expected) in [
        ("", Ok(())),
        ("invalid", Err(UP)),
        (
            r#"{"errors":{"movies":1}}"#,
            Err(StatusCode::UNPROCESSABLE_ENTITY),
        ),
        (
            r#"{"error":"rejected"}"#,
            Err(StatusCode::UNPROCESSABLE_ENTITY),
        ),
        (r#"{"errors":false,"errored":0}"#, Ok(())),
    ] {
        let remote = stub(
            Mdblist,
            WATCHLIST,
            Router::new().fallback(any(move || async move { body })),
        )
        .await;
        assert_eq!(
            remote.write("/sync/watched/remove", json!({})).await,
            expected
        );
    }
}

#[tokio::test]
async fn malformed_snapshots_fail_closed() {
    for data in [
        json!({}),
        json!({"movies":[{}]}),
        json!({"shows":true}),
        json!({"movies":[{"ids":{"imdb":"tt1"},"rating":"invalid"}]}),
    ] {
        let router = Router::new().fallback(get(move || async move { Json(data) }));
        let remote = stub(
            Mdblist,
            Features {
                ratings: true,
                favourites: false,
                ..WATCHLIST
            },
            router,
        )
        .await;
        assert!(matches!(remote.read().await, Err(UP)));
    }
}

#[tokio::test]
async fn simkl_existing_runtime_and_cached_anime_avoid_extra_requests() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let router = Router::new().fallback(get(move |uri: Uri| {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::Relaxed);
            let anime = json!({"ids":{"simkl":1,"imdb":"tt1"},"runtime":25});
            Ok::<_, StatusCode>(Json(match uri.path() {
                "/sync/activities" => json!({"all":"v1"}),
                "/sync/all-items" => json!({"anime":[{"anime":anime,"status":"watching"}]}),
                "/sync/playback" => json!([
                    {"anime":{"ids":anime["ids"]},"episode":{"season":1,"number":2},"progress":30},
                    {"movie":{"ids":{"simkl":2,"imdb":"tt2"}},"runtime":90,"progress":40},
                    {"show":{"ids":{"imdb":"tt3"}},"episode":{"season":1,"number":1},"progress":50}
                ]),
                _ => return Err(StatusCode::TOO_MANY_REQUESTS),
            }))
        }
    }));
    let remote = stub(
        Simkl,
        Features {
            progress: true,
            ..WATCHLIST
        },
        router,
    )
    .await;
    for _ in 0..2 {
        let rows = remote.read().await.unwrap().items;
        assert_eq!(rows[0]["durationMs"], 1_500_000);
        assert_eq!(rows[1]["positionMs"], 2_160_000);
        assert_eq!(rows[2]["progressPercent"], 50.0);
    }
    assert_eq!(calls.load(Ordering::Relaxed), 5);
}

#[tokio::test]
async fn malformed_simkl_library_cannot_clear_a_collection() {
    for value in [
        Value::Null,
        json!([]),
        json!({"error":"busy"}),
        json!({"movies":{}}),
        json!({"shows":[{}]}),
    ] {
        let router = Router::new()
            .route(
                "/sync/activities",
                get(|| async { Json(json!({"all":"v1"})) }),
            )
            .fallback(get(move || async move { Json(value) }));
        let remote = stub(Simkl, WATCHLIST, router).await;
        assert!(matches!(remote.read().await, Err(UP)));
        assert!(remote.cache.lock().await.is_none());
    }
}

#[tokio::test]
async fn series_scrobbles_have_service_specific_shapes_and_bounded_progress() {
    for service in [Mdblist, Trakt, Simkl, Wetrakr] {
        let router = Router::new().fallback(post(move |Json(body): Json<Value>| async move {
            assert_eq!(body["progress"], 99.9);
            assert_eq!(body["show"]["ids"]["tvdb"], 123);
            if service == Mdblist {
                assert_eq!(body["show"]["episode"], 4)
            } else {
                assert_eq!(body["episode"]["number"], 4)
            }
            StatusCode::NO_CONTENT
        }));
        let remote = stub(
            service,
            Features {
                progress: true,
                ..WATCHLIST
            },
            router,
        )
        .await;
        let mut event:Event=serde_json::from_value(json!({"id":"a","at":1,"event":"pause","metaId":"tvdb:123","positionMs":150,"durationMs":100})).unwrap();
        assert_eq!(remote.send("series", &event).await, Err(BAD));
        event.episode = Some(4);
        event.season = Some(0);
        remote.send("series", &event).await.unwrap();
        event.event = "rated".into();
        if service == Simkl {
            assert_eq!(
                remote.send("series", &event).await,
                Err(StatusCode::UNPROCESSABLE_ENTITY)
            );
        }
        event.season = None;
        assert_eq!(remote.send("series", &event).await, Err(BAD));
        event.meta_id = "unknown".into();
        assert_eq!(remote.send("movie", &event).await, Err(BAD));
    }
}
