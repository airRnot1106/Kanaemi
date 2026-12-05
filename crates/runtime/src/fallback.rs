//! Asks a conversion server on this machine for a reading no dictionary has,
//! over the HTTP API that karukan-server and sweet-server share.

use kanaemi_config::FallbackServer;
use kanaemi_engine::Fallback;
use serde_json::{Value, json};
use ureq::Agent;

/// The most of an answer read. A few candidates take far less; a longer
/// answer is not from such a server.
const MAX_ANSWER_BYTES: u64 = 64 * 1024;

/// A conversion server, asked over a connection the agent keeps open.
pub(crate) struct ServerFallback {
    agent: Agent,
    /// Written with the address itself, so it is never looked up.
    url: String,
}

impl ServerFallback {
    pub(crate) fn new(server: FallbackServer) -> Self {
        let agent = Agent::config_builder()
            // A proxy from the environment would take what is typed off this
            // machine, and away from the server it names.
            .proxy(None)
            .timeout_global(Some(server.timeout))
            .build()
            .into();
        Self {
            agent,
            url: format!("http://{}/api/kanji/convert", server.address),
        }
    }

    fn ask(&self, reading: &str, context: &str, limit: usize) -> Result<Vec<String>, ureq::Error> {
        let request = json!({
            "hiragana": reading,
            "context": context,
            "num_candidates": limit,
        });
        let body = self
            .agent
            .post(&self.url)
            .content_type("application/json")
            .send(request.to_string())?
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_vec()?;
        let answer: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let candidates = answer
            .get("candidates")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        Ok(candidates)
    }
}

impl Fallback for ServerFallback {
    fn convert(&self, reading: &str, context: &str, limit: usize) -> Vec<String> {
        self.ask(reading, context, limit).unwrap_or_else(|error| {
            // At debug: a server that is not running fails every reading.
            tracing::debug!(%error, "conversion server not answered");
            Vec::new()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use kanaemi_config::Settings;
    use serde_json::json;

    use super::*;
    use crate::captured::logged;
    use crate::fake_server::{FakeServer, Reply};

    const TIMEOUT: Duration = Duration::from_millis(100);

    /// How much past the wait an answer given up on may still take.
    const MARGIN: Duration = Duration::from_millis(400);

    fn client(server: &FakeServer) -> ServerFallback {
        ServerFallback::new(FallbackServer {
            address: server.address,
            timeout: TIMEOUT,
        })
    }

    fn convert(server: &FakeServer) -> Vec<String> {
        client(server).convert("きかいがくしゅう", "", 3)
    }

    #[test]
    fn the_server_s_candidates_are_given_in_its_order() {
        let server = FakeServer::giving(r#"{"candidates":["機械学習","機会学習","器械学習"]}"#);
        assert_eq!(convert(&server), ["機械学習", "機会学習", "器械学習"]);
    }

    #[test]
    fn the_server_is_sent_the_reading_the_context_and_how_many_candidates_to_give() {
        let server = FakeServer::giving(r#"{"candidates":[]}"#);
        client(&server).convert("がくしゅう", "機械", 3);
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/api/kanji/convert");
        assert_eq!(
            requests[0].body,
            json!({"hiragana": "がくしゅう", "context": "機械", "num_candidates": 3})
        );
    }

    #[test]
    fn what_the_answer_has_besides_the_candidates_is_not_read() {
        let karukan = r#"{"input":"きかいがくしゅう","output":"機械学習","candidates":["機械学習","機会学習"],"elapsed_ms":12.5,"model":{"name":"x"}}"#;
        assert_eq!(
            convert(&FakeServer::giving(karukan)),
            ["機械学習", "機会学習"]
        );
    }

    #[test]
    fn an_answer_with_only_the_candidates_is_read() {
        let sweet = r#"{"candidates":["機械学習"]}"#;
        assert_eq!(convert(&FakeServer::giving(sweet)), ["機械学習"]);
    }

    #[test]
    fn several_readings_are_asked_over_one_connection() {
        let server = FakeServer::giving(r#"{"candidates":["機械学習"]}"#);
        let client = client(&server);
        for _ in 0..3 {
            assert_eq!(client.convert("きかいがくしゅう", "", 3), ["機械学習"]);
        }
        assert_eq!(server.requests().len(), 3);
        assert_eq!(server.connections(), 1);
    }

    #[test]
    fn an_answer_later_than_the_wait_gives_no_candidates_once_the_wait_is_over() {
        let server = FakeServer::replying(Reply::Answer {
            delay: TIMEOUT * 5,
            status: 200,
            body: r#"{"candidates":["機械学習"]}"#.into(),
        });
        let start = Instant::now();
        assert_eq!(convert(&server), Vec::<String>::new());
        assert!(start.elapsed() < TIMEOUT + MARGIN, "{:?}", start.elapsed());
    }

    #[test]
    fn a_server_that_never_answers_gives_no_candidates_once_the_wait_is_over() {
        let server = FakeServer::replying(Reply::Never);
        let start = Instant::now();
        assert_eq!(convert(&server), Vec::<String>::new());
        assert!(start.elapsed() < TIMEOUT + MARGIN, "{:?}", start.elapsed());
    }

    #[test]
    fn an_answer_that_is_not_ok_gives_no_candidates() {
        let server = FakeServer::replying(Reply::Answer {
            delay: Duration::ZERO,
            status: 500,
            body: r#"{"candidates":["機械学習"]}"#.into(),
        });
        assert_eq!(convert(&server), Vec::<String>::new());
    }

    #[test]
    fn an_answer_that_is_not_json_with_candidates_gives_none() {
        for body in ["機械学習", "", "[]", r#"{"candidates":"機械学習"}"#] {
            assert_eq!(convert(&FakeServer::giving(body)), Vec::<String>::new());
        }
    }

    #[test]
    fn an_answer_too_long_to_be_a_few_candidates_gives_none() {
        let padding = "x".repeat(MAX_ANSWER_BYTES as usize);
        let body = format!(r#"{{"candidates":["機械学習"],"padding":"{padding}"}}"#);
        assert_eq!(convert(&FakeServer::giving(&body)), Vec::<String>::new());
    }

    #[test]
    fn no_server_listening_gives_no_candidates_and_logs_nothing_at_info() {
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let client = ServerFallback::new(FallbackServer {
            address,
            timeout: TIMEOUT,
        });
        let log = logged(|| assert_eq!(client.convert("きかい", "", 3), Vec::<String>::new()));
        assert_eq!(log, "");
    }

    /// Runs only with `KANAEMI_FALLBACK_URL` set to a conversion server
    /// running on this machine.
    #[test]
    fn a_running_conversion_server_converts_a_reading_no_dictionary_has() {
        let Ok(url) = std::env::var("KANAEMI_FALLBACK_URL") else {
            return;
        };
        let text = format!("[fallback]\nurl = \"{url}\"\ntimeout_ms = 1000");
        let (settings, problems) = Settings::load(text, Path::new("/nonexistent"));
        assert_eq!(problems, []);
        let client = ServerFallback::new(settings.fallback.expect("a server on this machine"));
        let candidates = client.convert("きかいがくしゅう", "", 3);
        assert!(
            candidates.contains(&"機械学習".to_owned()),
            "{candidates:?}"
        );
    }
}
