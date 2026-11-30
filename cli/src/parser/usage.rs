use std::collections::BTreeMap;

/// Input includes cached input when the log reports it separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
}

impl TokenCounts {
    pub fn new(input: u64, output: u64) -> Self {
        Self { input, output }
    }

    pub fn saturating_add(self, other: Self) -> Self {
        Self::new(
            self.input.saturating_add(other.input),
            self.output.saturating_add(other.output),
        )
    }
}

/// An empty map means no usage was recorded. A missing model has its own total.
#[derive(Debug, Clone, Default)]
pub struct ModelUsage(BTreeMap<Option<String>, TokenCounts>);

impl ModelUsage {
    pub fn record(&mut self, model: Option<&str>, tokens: TokenCounts) {
        let model = model
            .map(str::trim)
            .filter(|name| !name.is_empty() && !name.chars().any(char::is_control))
            .map(str::to_owned);
        self.0
            .entry(model)
            .and_modify(|total| *total = total.saturating_add(tokens))
            .or_insert(tokens);
    }

    pub fn merge(&mut self, other: &Self) {
        for (model, tokens) in other.iter() {
            self.record(model, tokens);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (Option<&str>, TokenCounts)> {
        self.0
            .iter()
            .map(|(model, tokens)| (model.as_deref(), *tokens))
    }

    pub fn total(&self) -> Option<TokenCounts> {
        self.0.values().copied().reduce(TokenCounts::saturating_add)
    }
}
