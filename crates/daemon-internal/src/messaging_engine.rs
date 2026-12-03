//! The messaging engine of a daemon run, parsed from its name.

use std::str::FromStr;

/// The engine that carries the messages of a daemon run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessagingEngine {
    /// A honezd router that the daemon starts carries the messages.
    Honez,
    /// An in-process mock carries the messages: for tests that need no router.
    Mock,
}

/// A name that is not the name of a [`MessagingEngine`].
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown messaging engine `{0}`: use `honez` or `mock`")]
pub struct UnknownMessagingEngine(String);

impl FromStr for MessagingEngine {
    type Err = UnknownMessagingEngine;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "honez" => Ok(Self::Honez),
            "mock" => Ok(Self::Mock),
            unknown => Err(UnknownMessagingEngine(unknown.to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_engine_parses_from_its_name() {
        assert_eq!("honez".parse(), Ok(MessagingEngine::Honez));
        assert_eq!("mock".parse(), Ok(MessagingEngine::Mock));
    }

    /// A daemon must not run without its router because of a typing error, an
    /// engine name in another case, or a name of an earlier peppy.
    #[test]
    fn an_unknown_name_is_refused_with_the_valid_names() {
        for unknown in ["zenoh", "Honez", "", "honez "] {
            let error = unknown
                .parse::<MessagingEngine>()
                .expect_err("only `honez` and `mock` name an engine");
            assert_eq!(
                error.to_string(),
                format!("unknown messaging engine `{unknown}`: use `honez` or `mock`")
            );
        }
    }
}
