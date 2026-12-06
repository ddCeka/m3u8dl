use thiserror::Error;

#[derive(Error, Debug)]
pub enum M3u8dlError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("Invalid URL: {0}")]
    Url(#[from] url::ParseError),

    #[error("Manifest parse error: {0}")]
    Parse(String),

    #[error("XML parse error: {0}")]
    Xml(#[from] quick_xml::Error),

    #[error("Decryption error: {0}")]
    Crypto(String),

    #[error("External tool '{tool}' failed: {message}")]
    ExternalTool { tool: String, message: String },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("No matching streams found")]
    NoStreamsFound,

    #[error("Download cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, M3u8dlError>;
