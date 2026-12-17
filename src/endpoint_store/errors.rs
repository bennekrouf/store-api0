#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("Database error: {0}")]
    Database(String),
    #[error("Connection pool error: {0}")]
    Pool(String),
    #[error("Resource not found: {0}")]
    NotFound(String),
    #[error("Invalid input: {0}")]
    InvalidInput(String),
    /// The tool is switched off by a workspace admin (kill_switch). Carries the
    /// refusal body the store answers with.
    #[error("Tool disabled: {0}")]
    ToolDisabled(String),
}

impl From<tokio_postgres::Error> for StoreError {
    fn from(err: tokio_postgres::Error) -> Self {
        let error_str = err.to_string();
        if error_str.contains("connection") || error_str.contains("timeout") {
            StoreError::Pool(format!("Database unavailable: {}", error_str))
        } else {
            StoreError::Database(error_str)
        }
    }
}

impl From<deadpool_postgres::PoolError> for StoreError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        let error_str = format!("{:?}", err);
        if error_str.contains("timeout") || error_str.contains("closed") {
            StoreError::Pool(format!("Database unavailable: {}", error_str))
        } else {
            StoreError::Pool(format!("Database pool error: {}", error_str))
        }
    }
}
