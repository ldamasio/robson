//! The rehearsal venue's own rules (C7-DESIGN-r2 §1.3), on loopback.

use super::*;

const UID: &str = "354937868";

async fn venue() -> SpotRehearsalVenue {
    let account = Account {
        uid: UID.to_string(),
        quote: "1805".to_string(),
    };
    SpotRehearsalVenue::start(&account, r#"{"keys":[]}"#.to_string()).await.unwrap()
}

/// `GET` `route` with `query`, signed with `key` when given (and a valid
/// signature unless `forged`): the status and body.
async fn get(
    venue: &SpotRehearsalVenue,
    route: Route,
    query: &str,
    key: Option<&str>,
    forged: bool,
) -> (u16, String) {
    let mut query = query.to_string();
    if key.is_some() {
        let signature = if forged {
            "0".repeat(64)
        } else {
            hmac_hex(&query)
        };
        query = format!("{query}&signature={signature}");
    }
    let mut request =
        reqwest::Client::new().get(format!("{}{}?{query}", venue.url(), route.path()));
    if let Some(key) = key {
        request = request.header("X-MBX-APIKEY", key);
    }
    let response = request.send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

#[test]
fn every_known_route_has_its_own_path() {
    for route in Route::KNOWN {
        assert_eq!(Route::of(route.path()), route);
    }
    assert_eq!(Route::of("/api/v3/order"), Route::Other);
    assert_eq!(Route::of(""), Route::Other);
    let ordinary: Vec<_> =
        Route::KNOWN.into_iter().filter(|r| Phase::Ordinary.serves(*r)).collect();
    assert_eq!(ordinary, [Route::Time, Route::Klines]);
    let certificate = Route::KNOWN.into_iter().filter(|r| Phase::Certificate.serves(*r)).count();
    assert_eq!(certificate, 9);
    assert!(!Phase::Certificate.serves(Route::Other) && !Phase::Ordinary.serves(Route::Other));
}

/// The certificate's phase: the clean ACCOUNT of the UID and quote, signed
/// only with the fixture key and a valid signature; the rules; TIME on the
/// window's offset; no kline.
#[tokio::test]
async fn the_certificate_phase_serves_the_certificate_s_reads_only() {
    let venue = venue().await;
    venue.begin("P1", Phase::Certificate, 0);
    let (status, body) = get(&venue, Route::Account, "timestamp=1", Some(API_KEY), false).await;
    assert_eq!(status, 200, "{body}");
    let account: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(account["uid"], 354_937_868_u64);
    assert_eq!(account["balances"][1]["asset"], "USDT");
    assert_eq!(account["balances"][1]["free"], "1805");
    assert_eq!(account["balances"][1]["locked"], "0.00000000");
    assert_eq!(account["balances"][0]["free"], "0.00000000");
    assert_eq!(get(&venue, Route::Account, "timestamp=1", Some(API_KEY), true).await.0, 400);
    assert_eq!(get(&venue, Route::Account, "timestamp=1", Some("other"), false).await.0, 400);
    assert_eq!(get(&venue, Route::Account, "timestamp=1", None, false).await.0, 400);
    for route in [
        Route::OpenOrders,
        Route::OpenOrderLists,
        Route::UsdmPositions,
        Route::UsdmOpenOrders,
        Route::UsdmOpenAlgoOrders,
    ] {
        assert_eq!(
            get(&venue, route, "timestamp=1", Some(API_KEY), false).await,
            (200, "[]".into())
        );
    }
    let (status, rules) = get(&venue, Route::ExchangeInfo, "symbol=BTCUSDT", None, false).await;
    assert!(status == 200 && rules.contains("BTCUSDT"), "{rules}");
    assert_eq!(
        get(&venue, Route::Commission, "symbol=BTCUSDT&timestamp=1", Some(API_KEY), false)
            .await
            .0,
        200
    );
    assert_eq!(get(&venue, Route::Klines, "startTime=60000", None, false).await.0, 400);
    let before = real_ms();
    let (status, time) = get(&venue, Route::Time, "", None, false).await;
    let served: serde_json::Value = serde_json::from_str(&time).unwrap();
    let served = served["serverTime"].as_i64().unwrap();
    assert!(status == 200 && before <= served && served <= real_ms(), "{time}");
    venue.end("P1");
    let records = venue.records("P1");
    assert_eq!(records.len(), 13);
    assert_eq!(venue.rejected("P1"), 4);
    assert_eq!(records[1].signature, Some(false));
    assert_eq!(records[9].signature, None);
    assert_eq!((venue.unserved("P1"), venue.outside()), (0, 0));
}

/// After certification: TIME on the offset and the kline of its own
/// minute, nothing else; outside every window, nothing.
#[tokio::test]
async fn the_ordinary_phase_serves_time_and_klines_only() {
    let venue = venue().await;
    let offset = 59 * 86_400_000;
    venue.begin("P2", Phase::Ordinary, offset);
    let before = real_ms();
    let (status, time) = get(&venue, Route::Time, "", None, false).await;
    let served: serde_json::Value = serde_json::from_str(&time).unwrap();
    let served = served["serverTime"].as_i64().unwrap() - offset;
    assert!(status == 200 && before <= served && served <= real_ms(), "{time}");
    let start = 1_798_761_540_000_i64;
    let query = format!("symbol=BTCUSDT&interval=1m&startTime={start}&limit=1");
    let (status, rows) = get(&venue, Route::Klines, &query, None, false).await;
    assert_eq!(status, 200);
    let rows: serde_json::Value = serde_json::from_str(&rows).unwrap();
    assert_eq!(
        rows,
        serde_json::json!([[start, "0", "0", "0", "97000.5", "0", start + 59_999]])
    );
    let odd = format!("symbol=BTCUSDT&interval=1m&startTime={}&limit=1", start + 1);
    assert_eq!(get(&venue, Route::Klines, &odd, None, false).await.0, 400);
    assert_eq!(get(&venue, Route::Klines, "symbol=BTCUSDT", None, false).await.0, 400);
    for route in [Route::Account, Route::Commission, Route::UsdmPositions] {
        assert_eq!(
            get(&venue, route, "timestamp=1", Some(API_KEY), false).await.0,
            400,
            "{route:?}"
        );
    }
    assert_eq!(get(&venue, Route::ExchangeInfo, "", None, false).await.0, 400);
    let posted = reqwest::Client::new()
        .post(format!("{}{}", venue.url(), Route::Time.path()))
        .send();
    assert_eq!(posted.await.unwrap().status().as_u16(), 400);
    venue.end("P2");
    let records = venue.records("P2");
    assert_eq!(records[1].start_time(), Some(start));
    assert_eq!(records.last().map(|r| r.method.as_str()), Some("POST"));
    assert_eq!((venue.count("P2"), venue.rejected("P2")), (9, 7));
    assert_eq!(get(&venue, Route::Time, "", None, false).await.0, 400);
    assert_eq!(venue.outside(), 1);
    assert_eq!(venue.count("P2"), 9);
}

/// The JWKS listener serves its fixture at `/jwks` only.
#[tokio::test]
async fn the_jwks_listener_serves_its_fixture_only() {
    let venue = venue().await;
    let client = reqwest::Client::new();
    let served = client.get(venue.jwks_url()).send().await.unwrap();
    assert_eq!(served.status().as_u16(), 200);
    assert_eq!(served.text().await.unwrap(), r#"{"keys":[]}"#);
    let other = venue.jwks_url().replace("/jwks", "/certs");
    assert_eq!(client.get(other).send().await.unwrap().status().as_u16(), 400);
    assert_eq!(venue.jwks(), (1, 1));
    assert!(venue.all_records().is_empty());
}

#[tokio::test]
#[should_panic(expected = "still open")]
async fn a_window_opens_only_after_the_last_closed() {
    let venue = venue().await;
    venue.begin("P1", Phase::Certificate, 0);
    venue.begin("P2", Phase::Ordinary, 0);
}
