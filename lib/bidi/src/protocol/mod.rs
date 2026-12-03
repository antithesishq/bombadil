//! The commands and events Bombadil uses, written by hand from the
//! specification at <https://w3c.github.io/webdriver-bidi/>.

macro_rules! command {
    ($type:ty, $method:literal, $response:ty) => {
        impl $crate::Command for $type {
            const METHOD: &'static str = $method;
            type Response = $response;
        }
    };
}

macro_rules! event {
    ($type:ident, $method:literal, $params:ty) => {
        #[derive(Debug, Clone, serde::Deserialize)]
        #[serde(transparent)]
        pub struct $type(pub $params);

        impl $crate::Event for $type {
            const METHOD: &'static str = $method;
        }
    };
}

pub mod browser;
pub mod browsing_context;
pub mod cdp;
pub mod input;
pub mod log;
pub mod network;
pub mod permissions;
pub mod script;
pub mod session;
pub mod storage;
