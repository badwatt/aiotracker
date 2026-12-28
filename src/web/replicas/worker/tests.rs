use super::*;

fn rating(at: i64, value: f64) -> Change {
    Change {
        initial: false,
        kind: "movie".into(),
        event: serde_json::from_value(
            json!({"id":"a","metaId":"tt1","event":"rated","at":at,"rating":value}),
        )
        .unwrap(),
    }
}

#[test]
fn conflict_policy_respects_newer_dates_and_initial_destination_values() {
    let mut incoming = rating(200, 7.0);
    assert!(reconciled(&incoming, Some(&rating(300, 8.0))));
    assert!(!reconciled(&incoming, Some(&rating(100, 8.0))));
    assert!(!reconciled(&incoming, Some(&rating(0, 8.0))));
    assert!(reconciled(&incoming, Some(&rating(100, 7.0))));
    incoming.initial = true;
    assert!(reconciled(&incoming, Some(&rating(100, 8.0))));
    assert!(!reconciled(&incoming, None));
}

#[test]
fn late_ack_and_exponential_retry_cannot_erase_a_newer_job() {
    let db = Connection::open_in_memory().unwrap();
    let app = App::<Remote>::new(db).unwrap();
    let db = app.db.try_lock().unwrap();
    replica::store(&db, "target", &rating(100, 5.0), true).unwrap();
    let previous = jobs(&db, "target").unwrap().remove(0);
    replica::store(&db, "target", &rating(200, 7.0), true).unwrap();
    complete(&db, previous.id).unwrap();
    let current = jobs(&db, "target").unwrap().remove(0);
    assert_eq!(current.change.event.rating, Some(7.0));
    for seconds in [5, 10, 20] {
        let pending = jobs(&db, "target").unwrap().remove(0);
        retry(
            &db,
            "target",
            &[&pending],
            StatusCode::BAD_GATEWAY,
            0,
            false,
        )
        .unwrap();
        let delay: i64 = db
            .query_row("SELECT due-unixepoch() FROM replica_items", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!((seconds - 1..=seconds).contains(&delay));
        db.execute("UPDATE replica_items SET due=0", []).unwrap();
    }
    retry(
        &db,
        "target",
        &[&current],
        StatusCode::UNPROCESSABLE_ENTITY,
        0,
        false,
    )
    .unwrap();
    assert!(jobs(&db, "target").unwrap().is_empty());
    replica::store(&db, "target", &rating(300, 9.0), true).unwrap();
    assert_eq!(jobs(&db, "target").unwrap()[0].attempts, 0);
}

#[test]
fn initial_review_lists_conflicts_without_scheduling_overwrites() {
    let snapshot = |rating| Snapshot {
        ratings: Some(vec![json!({"type":"movie","metaId":"tt1","rating":rating})]),
        ..Default::default()
    };
    let mut review = Review {
        service: "trakt".into(),
        ..Default::default()
    };
    let f = Features {
        history: false,
        favourites: false,
        progress: false,
        ratings: true,
    };
    let plan = review.compare(&snapshot(7), &snapshot(2), f);
    assert_eq!(review.conflicts.len(), 1);
    assert_eq!(review.counts, [0; 4]);
    assert!(!plan.entries[0].1);
}
