//! With a cost limit, the price of a request is checked before it is sent.
//! A provider that asks for one batch in several requests would spend past
//! that check, so a paid one sends each batch once.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::provider::{LangPair, TranslationOptions, TranslationProvider};
use crate::database::Database;
use crate::error::Result;
use crate::glossary::Glossary;
use crate::models::{ProgressEvent, TranslationRequest, TranslationResult};

/// Leaves out `translate_partial`: the caller then uses `translate`.
struct WholeBatches(Arc<dyn TranslationProvider>);

#[async_trait]
impl TranslationProvider for WholeBatches {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn name(&self) -> &str {
        self.0.name()
    }
    fn is_free(&self) -> bool {
        self.0.is_free()
    }
    fn requires_api_key(&self) -> bool {
        self.0.requires_api_key()
    }
    fn supports_instructions(&self) -> bool {
        self.0.supports_instructions()
    }
    fn effective_model(&self) -> Option<&str> {
        self.0.effective_model()
    }
    fn model_policy(&self) -> Option<&crate::model_policy::ModelPolicy> {
        self.0.model_policy()
    }
    fn supports_token_pricing(&self) -> bool {
        self.0.supports_token_pricing()
    }
    fn supported_languages(&self) -> Vec<LangPair> {
        self.0.supported_languages()
    }
    async fn translate(&self, requests: &[TranslationRequest]) -> Result<Vec<TranslationResult>> {
        self.0.translate(requests).await
    }
    async fn estimate_cost(&self, char_count: usize, target_lang: &str) -> Option<f64> {
        self.0.estimate_cost(char_count, target_lang).await
    }
    async fn health_check(&self) -> Result<()> {
        self.0.health_check().await
    }
}

/// Translate with the providers of `chain` in order, each for what is still pending.
#[allow(clippy::too_many_arguments)]
pub async fn run_fallback_chain(
    chain: &[String],
    resolve: &(dyn Fn(&str) -> Option<Arc<dyn TranslationProvider>> + Send + Sync),
    db: Arc<Database>,
    glossary: Arc<Glossary>,
    opts: TranslationOptions,
    tx: mpsc::Sender<ProgressEvent>,
    job_id: String,
    cancel: CancellationToken,
) -> Result<()> {
    let limited = opts.cost_limit_usd.is_some();
    let resolve = |id: &str| -> Option<Arc<dyn TranslationProvider>> {
        let provider = resolve(id)?;
        if limited && !provider.is_free() && provider.supports_token_pricing() {
            return Some(Arc::new(WholeBatches(provider)));
        }
        Some(provider)
    };
    super::manager::run_fallback_chain(chain, &resolve, db, glossary, opts, tx, job_id, cancel)
        .await
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::error::LocustError;
    use crate::models::StringEntry;

    /// Answers a batch in one request, or line by line in `translate_partial`.
    struct Splitting {
        free: bool,
        calls: Mutex<Vec<usize>>,
    }

    impl Splitting {
        fn answer(&self, requests: &[TranslationRequest]) -> Vec<TranslationResult> {
            self.calls.lock().unwrap().push(requests.len());
            let answer = |request: &TranslationRequest| TranslationResult {
                entry_id: request.entry_id.clone(),
                translation: format!("es: {}", request.source),
                detected_source_lang: None,
                provider: "splitting".into(),
                tokens_used: Some(2),
                input_tokens: Some(1),
                output_tokens: Some(1),
                cost_usd: Some(0.001),
            };
            requests.iter().map(answer).collect()
        }
    }

    #[async_trait]
    impl TranslationProvider for Splitting {
        fn id(&self) -> &str {
            "mock"
        }
        fn name(&self) -> &str {
            "Splitting"
        }
        fn is_free(&self) -> bool {
            self.free
        }
        fn requires_api_key(&self) -> bool {
            false
        }
        fn supports_token_pricing(&self) -> bool {
            true
        }
        async fn translate(
            &self,
            requests: &[TranslationRequest],
        ) -> Result<Vec<TranslationResult>> {
            Ok(self.answer(requests))
        }
        async fn translate_partial(
            &self,
            requests: &[TranslationRequest],
            successes: &mut Vec<TranslationResult>,
        ) -> Option<Vec<(String, LocustError)>> {
            for request in requests.chunks(1) {
                successes.extend(self.answer(request));
            }
            Some(Vec::new())
        }
        async fn estimate_cost(&self, _: usize, _: &str) -> Option<f64> {
            Some(0.001)
        }
        async fn health_check(&self) -> Result<()> {
            Ok(())
        }
    }

    async fn calls(free: bool, cost_limit_usd: Option<f64>) -> Vec<usize> {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let row = |i: usize| StringEntry::new(format!("row{i}"), format!("Line {i}"), "a".into());
        db.save_entries(&[row(1), row(2), row(3)]).unwrap();
        let calls = Mutex::default();
        let provider = Arc::new(Splitting { free, calls });
        let (tx, mut rx) = mpsc::channel(100);
        let opts = TranslationOptions {
            source_lang: "en".into(),
            target_lang: "es".into(),
            cost_limit_usd,
            ..Default::default()
        };
        let resolve = |_: &str| -> Option<Arc<dyn TranslationProvider>> { Some(provider.clone()) };
        run_fallback_chain(
            &["mock".into()],
            &resolve,
            db.clone(),
            Arc::new(Glossary::new(db.clone())),
            opts,
            tx,
            "job".into(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        while rx.recv().await.is_some() {}
        for i in 1..=3 {
            let saved = db.get_entry(&format!("row{i}")).unwrap().unwrap();
            assert_eq!(saved.translation, Some(format!("es: Line {i}")));
        }
        let calls = provider.calls.lock().unwrap();
        calls.clone()
    }

    #[tokio::test]
    async fn a_cost_limit_lets_a_paid_provider_send_each_batch_once() {
        assert_eq!(calls(false, Some(5.0)).await, [3]);
        assert_eq!(calls(false, None).await, [1, 1, 1]);
        assert_eq!(calls(true, Some(5.0)).await, [1, 1, 1]);
    }
}
