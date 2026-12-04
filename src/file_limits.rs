pub(crate) const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug)]
pub(crate) struct FileReadTooLarge;

impl std::fmt::Display for FileReadTooLarge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("file exceeds the text size limit")
    }
}

impl std::error::Error for FileReadTooLarge {}
