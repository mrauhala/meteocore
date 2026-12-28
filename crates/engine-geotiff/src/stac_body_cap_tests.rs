//! The bodies a STAC client reads are held to their caps on the bytes read,
//! whatever the answer states of its length: a whole asset download to
//! `catalog::MAX_REMOTE_FILE_SIZE`, a collection document or an `/items`
//! page to `stac::STAC_MAX_PAGE_BYTES`. The caps are lowered so that small
//! bodies reach them.

use super::*;
use crate::stac::{BodyLimits, StacClient};
use axum::response::IntoResponse;

/// What the client-level test lowers every body cap to.
const CAP: usize = 1024;

/// `body` in 100-byte chunks, sent without a `Content-Length`.
fn unstated(body: Vec<u8>) -> axum::response::Response {
    let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = body
        .chunks(100)
        .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
        .collect();
    axum::body::Body::from_stream(futures::stream::iter(chunks)).into_response()
}

/// A JSON document padded past [`CAP`], well within the default page cap.
fn padded(mut document: serde_json::Value) -> Vec<u8> {
    document["description"] = "x".repeat(2 * CAP).into();
    serde_json::to_vec(&document).unwrap()
}

/// Serve assets of any size, with and without a `Content-Length`, one that
/// never ends, and a STAC collection and `/items` page past [`CAP`]: the
/// collection with its length, the page without. Returns the base URL.
async fn serve_bodies() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let number = |n: String| n.parse::<usize>().unwrap();
    let collection = padded(serde_json::json!({
        "extent": {
            "spatial": { "bbox": [[19.0, 59.0, 32.0, 70.5]] },
            "temporal": { "interval": [["2026-04-06T04:00:00Z", null]] },
        },
    }));
    let page = padded(serde_json::json!({
        "type": "FeatureCollection",
        "features": [{
            "type": "Feature",
            "id": "item-0",
            "properties": { "datetime": "2026-04-06T04:00:00Z" },
            "assets": { "data": { "href": format!("{base}/stated/16") } },
        }],
        "links": [],
    }));
    let app = axum::Router::new()
        .route(
            "/stated/{n}",
            axum::routing::get(
                move |axum::extract::Path(n): axum::extract::Path<String>| async move {
                    vec![0u8; number(n)]
                },
            ),
        )
        .route(
            "/unstated/{n}",
            axum::routing::get(
                move |axum::extract::Path(n): axum::extract::Path<String>| async move {
                    unstated(vec![0u8; number(n)])
                },
            ),
        )
        .route(
            "/endless",
            axum::routing::get(|| async {
                let chunk = bytes::Bytes::from_static(&[0u8; 100]);
                let chunks =
                    futures::stream::repeat_with(move || Ok::<_, std::io::Error>(chunk.clone()));
                axum::body::Body::from_stream(chunks).into_response()
            }),
        )
        .route(
            "/collections/radar",
            axum::routing::get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    collection,
                )
                    .into_response()
            }),
        )
        .route(
            "/collections/radar/items",
            axum::routing::get(move || async move { unstated(page) }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// Whether `result` is the refusal of an asset over the cap.
fn too_large(result: Result<bytes::Bytes, DataServerError>) -> bool {
    matches!(result, Err(DataServerError::Engine(detail)) if detail.contains("too large"))
}

/// A whole asset download reads at most its cap, refused on a stated length
/// over it and otherwise once the bytes read pass it, so a body that never
/// ends is refused too; an asset at the cap downloads in full. A collection
/// document or `/items` page past the page cap is an invalid answer, with or
/// without its length; under the default cap both read as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stac_bodies_are_read_at_most_to_their_caps() {
    let base = serve_bodies().await;
    let client = |limits: Option<BodyLimits>| {
        let mut client = StacClient::new(
            &format!("{base}/collections/radar/items"),
            "data",
            vec![base.as_str().into()],
        )
        .unwrap();
        if let Some(limits) = limits {
            client.set_body_limits(limits);
        }
        client
    };
    let capped = client(Some(BodyLimits {
        asset_bytes: CAP as u64,
        page_bytes: CAP,
    }));
    assert_eq!(capped.max_asset_bytes(), CAP as u64);

    for route in ["stated", "unstated"] {
        let asset = capped
            .get_asset_async(&format!("{base}/{route}/{CAP}"))
            .await
            .unwrap_or_else(|e| panic!("{route}: an asset at the cap downloads: {e:?}"));
        assert_eq!(asset.len(), CAP, "{route}");
        let over = capped
            .get_asset_async(&format!("{base}/{route}/{}", CAP + 1))
            .await;
        assert!(too_large(over), "{route}: one byte over the cap");
    }
    let endless = tokio::time::timeout(
        Duration::from_secs(10),
        capped.get_asset_async(&format!("{base}/endless")),
    )
    .await
    .expect("refused once the bytes read pass the cap, not read to its end");
    assert!(too_large(endless), "a body that never ends");

    for (what, result) in [
        ("collection", capped.fetch_extent().map(drop)),
        ("items page", capped.fetch_items(None, None).map(drop)),
    ] {
        match result {
            Err(DataServerError::Engine(detail)) => assert!(detail.contains("invalid"), "{what}"),
            other => panic!("{what}: expected an invalid answer, got {other:?}"),
        }
    }

    let default = client(None);
    assert_eq!(
        default.max_asset_bytes(),
        catalog::MAX_REMOTE_FILE_SIZE,
        "the asset cap is the remote file cap"
    );
    let extent = default.fetch_extent().expect("the collection fits the cap");
    assert_eq!(extent.spatial_bbox, Some([19.0, 59.0, 32.0, 70.5]));
    let items = default
        .fetch_items(None, None)
        .expect("the page fits the cap");
    assert_eq!(items.len(), 1);
}

fn set_body_limits(engine: &mut GeoTiffEngine, limits: BodyLimits) {
    let StoreMode::RemoteStac { client } = &mut engine.store_mode else {
        unreachable!("a STAC engine")
    };
    client.set_body_limits(limits);
}

/// An item that states no `file:size`, on an asset host that answers HEAD
/// with 405 and sends the asset without a `Content-Length`, is downloaded
/// whole, as before, and that download reads at most the asset cap. Under
/// the asset's size the poll's load fails and the item stays a stub, with
/// nothing of the asset kept; at its size a query loads it into memory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_whole_download_of_an_unstated_size_reads_at_most_the_cap() {
    let options = MockOptions {
        unsized_assets: true,
        ..MockOptions::default()
    };
    let mock = mock_stac_with(1, options).await;
    let time = mock.times[0];
    let size = std::fs::metadata(FIXTURE).unwrap().len();
    let mut engine = stac_engine(mock.items_url.clone(), mock.allowlist.clone());
    set_body_limits(
        &mut engine,
        BodyLimits {
            asset_bytes: size - 1,
            ..BodyLimits::default()
        },
    );
    let mut engine = Arc::new(engine);

    engine.poll_cycle().await;
    assert_eq!(full_gets(&mock), 1, "the item is downloaded whole");
    assert!(
        loaded_times(&engine).is_empty(),
        "over the cap: no metadata"
    );
    assert!(
        engine.catalog.load().entries.contains_key(&time),
        "the item stays a stub"
    );

    set_body_limits(
        Arc::get_mut(&mut engine).expect("no request is running"),
        BodyLimits {
            asset_bytes: size,
            ..BodyLimits::default()
        },
    );
    let response = query_position(&engine, (time, time))
        .await
        .expect("at the cap, the whole download serves it");
    assert_eq!(series_times(response), vec![time]);
    assert_eq!(full_gets(&mock), 2);
    assert!(matches!(
        *source_at(&engine, time),
        reader::DataSource::InMemory(_)
    ));
}
