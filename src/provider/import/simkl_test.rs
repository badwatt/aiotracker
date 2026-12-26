use super::*;
use axum::http::Uri;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn baseline_delta_removals_and_retry_through_addon() {
    let phase = Arc::new(AtomicUsize::new(0));
    let step = phase.clone();
    let api=Router::new().fallback(get(move |uri:Uri,Query(q):Query<HashMap<String,String>>|{
 let n=step.load(Ordering::SeqCst);async move{
 let date=if n==0{"2026-01-01T00:00:00Z"}else{"2026-01-02T00:00:00Z"};
 let movie=json!({"ids":{"simkl":1,"imdb":"tt123"}});
 let show=json!({"ids":{"simkl":2,"imdb":"tt456"}});
 let dropped=json!({"ids":{"simkl":3,"imdb":"tt789"}});
 if uri.path()=="/sync/activities"{return Ok(Json(json!({"all":date,"movies":{"removed_from_list":date},"tv_shows":{"rated_at":date}})))}
 if q.get("extended").is_some_and(|s|s=="simkl_ids_only"){
 if n==1{return Err(StatusCode::TOO_MANY_REQUESTS)}
 return Ok(Json(json!({"shows":[{"show":show},{"show":dropped}],"movies":[],"anime":[]})))
 }
 if n>0 {assert_eq!(q["date_from"],"2026-01-01T00:00:00Z");}
 if uri.path()=="/sync/ratings"{return Ok(Json(json!({"shows":[{"show":show,"user_rating":null}]})))}
 assert_eq!(uri.path(),"/sync/all-items");assert_eq!(q["include_all_episodes"],"yes");assert_eq!(q["extended"],"full");assert_eq!(q["episode_watched_at"],"yes");
 let seasons=json!([{"number":1,"episodes":[{"number":1,"watched_at":date}]}]);
 if n==0 {assert!(!q.contains_key("date_from"));Ok(Json(json!({"movies":[{"movie":movie,"status":"plantowatch"}],"shows":[{"show":show,"status":"completed","user_rating":9,"watched_episodes_count":1,"seasons":seasons},{"show":dropped,"status":"dropped","watched_episodes_count":1,"seasons":seasons}]})))}else{Ok(Json(json!({"shows":[{"show":dropped,"status":"plantowatch","watched_episodes_count":0}]})))}
 }}));
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut remote = Remote::new(Config {
        service: Simkl,
        client_id: "client".into(),
        token: "fake".into(),
        features: Features {
            favourites: true,
            history: true,
            progress: false,
            ratings: true,
        },
    })
    .unwrap();
    remote.base = format!("http://{}", upstream.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(upstream, api).await.unwrap() });
    let app = App::new(Connection::open_in_memory().unwrap()).unwrap();
    app.install("test", remote).await;
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/test/watch_state/pull.json",
        socket.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(socket, app.router()).await.unwrap() });
    let client = Client::new();
    let first: Value = client.get(&url).send().await.unwrap().json().await.unwrap();
    assert_eq!(
        first["watched"]["episodes"],
        json!(["tt456:1:1", "tt789:1:1"])
    );
    assert_eq!(first["watchlist"][0]["metaId"], "tt123");
    assert_eq!(first["ratings"][0]["rating"], 9);
    phase.store(1, Ordering::SeqCst);
    assert_eq!(client.get(&url).send().await.unwrap().status(), 429);
    phase.store(2, Ordering::SeqCst);
    let next: Value = client
        .get(&url)
        .query(&[("since", &first["version"])])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(next["version"], first["version"]);
    assert_eq!(
        next["watchlist"],
        json!([{"metaId":"tt789","type":"series"}])
    );
    assert_eq!(next["watched"]["episodes"], json!(["tt456:1:1"]));
    assert_eq!(next["ratings"], json!([]));
    println!("transition before {first}\ntransition after {next}");
}
