//! Wire-level round trip against an in-process Varlink peer.

use andy_varlink::{telephony, Connection};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

#[tokio::test]
async fn call_reply_error_and_stream() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("org.andy.Framework");
    let listener = UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (rd, mut wr) = s.into_split();
        let mut rd = BufReader::new(rd);
        for reply in [
            r#"{"parameters":{"call":{"id":1,"number":"+421900000000","direction":"outgoing","state":"dialing"}}}"#,
            r#"{"error":"org.andy.Telephony.NoService","parameters":{}}"#,
        ] {
            let mut buf = Vec::new();
            rd.read_until(0, &mut buf).await.unwrap();
            let msg: serde_json::Value = serde_json::from_slice(&buf[..buf.len() - 1]).unwrap();
            assert_eq!(msg["method"], "org.andy.Telephony.Dial");
            wr.write_all(reply.as_bytes()).await.unwrap();
            wr.write_all(&[0]).await.unwrap();
        }
        let mut buf = Vec::new();
        rd.read_until(0, &mut buf).await.unwrap();
        let msg: serde_json::Value = serde_json::from_slice(&buf[..buf.len() - 1]).unwrap();
        assert_eq!(msg["method"], "org.andy.Telephony.Monitor");
        assert_eq!(msg["more"], true);
        for (i, cont) in [true, false].iter().enumerate() {
            let r = serde_json::json!({"parameters": {"event": {"sms": {"id": i, "number": "1", "text": "x", "timestampUsec": 0, "incoming": true}}}, "continues": cont});
            wr.write_all(r.to_string().as_bytes()).await.unwrap();
            wr.write_all(&[0]).await.unwrap();
        }
    });

    let mut conn = Connection::connect(&path).await.unwrap();
    let mut t = telephony::Telephony::new(&mut conn);
    let r = t.dial(telephony::DialParams { number: "+421900000000".into() }).await.unwrap();
    assert_eq!(r.call.state, telephony::CallState::Dialing);
    let e = t.dial(telephony::DialParams { number: "x".into() }).await.unwrap_err();
    assert!(e.is(telephony::errors::NO_SERVICE));
    let mut s = t.monitor(telephony::MonitorParams {}).await.unwrap();
    let mut n = 0;
    while let Some(ev) = s.next().await {
        assert!(ev.unwrap().event.sms.is_some());
        n += 1;
    }
    assert_eq!(n, 2);
    server.await.unwrap();
}
