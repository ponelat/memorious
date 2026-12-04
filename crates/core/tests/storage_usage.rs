use memorious_core::event::MediaKind;
use memorious_core::journal::Journal;
use memorious_core::node::Node;

/// A journal with one text entry shows no media (the empty blob store's own ~1 MiB index is not media), and a photo shows up.
#[tokio::test]
async fn an_empty_blob_store_reads_as_no_media_and_a_photo_counts() {
    let dir = tempfile::tempdir().unwrap();
    let j = Journal::init(&dir.path().join("j"), "pw").unwrap();
    let n = Node::spawn(j).await.unwrap();
    n.journal().capture_text("one text entry").unwrap();
    let u = n.journal().storage_usage().unwrap();
    assert_eq!(u.blobs_bytes, 0, "{u:?}");
    assert!(u.db_bytes > 0 && u.db_bytes < 600_000, "{u:?}");
    n.capture_blob(MediaKind::Photo, vec![7u8; 300_000]).await.unwrap();
    let u = n.journal().storage_usage().unwrap();
    assert!(u.blobs_bytes >= 300_000, "{u:?}");
    n.shutdown().await;
}
