use crate::evaluate::testcase_cache::{Downloads, FetchError};
use crate::messages::{Testcase, TestcaseData};
use crate::util::input::InputPart;
use std::borrow::Cow;
use std::fs::File;
use std::io;
use std::sync::Arc;

/// Input or expected output of a testcase that is ready to be used.
#[derive(Debug, Clone)]
pub enum TestcaseContent {
    Inline(Arc<String>),
    File(Arc<File>),
}

impl TestcaseContent {
    pub fn as_part(&self) -> InputPart<'_> {
        match self {
            TestcaseContent::Inline(data) => InputPart::Bytes(data.as_bytes()),
            TestcaseContent::File(file) => InputPart::File(file),
        }
    }

    /// Loads the whole content into memory, only meant for comparing expected outputs.
    pub fn read_to_string(&self) -> io::Result<Cow<'_, str>> {
        let part = match self {
            TestcaseContent::Inline(data) => return Ok(Cow::Borrowed(data)),
            TestcaseContent::File(_) => self.as_part(),
        };

        let mut content = Vec::with_capacity(part.len()? as usize);
        part.for_each_chunk(|chunk| {
            content.extend_from_slice(chunk);
            Ok::<_, io::Error>(())
        })?;

        Ok(Cow::Owned(match String::from_utf8(content) {
            Ok(content) => content,
            Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
        }))
    }
}

pub struct TestcaseFiles {
    pub input: TestcaseContent,
    pub output: TestcaseContent,
}

impl TestcaseData {
    /// Downloads the file if it is a link that isn't cached yet.
    pub fn prepare(&self, downloads: &Downloads) -> Result<TestcaseContent, FetchError> {
        Ok(match self {
            TestcaseData::Inline(data) => TestcaseContent::Inline(Arc::clone(data)),
            TestcaseData::Remote(file) => TestcaseContent::File(Arc::new(downloads.open(file)?)),
        })
    }
}

impl Testcase {
    pub fn prepare(&self, downloads: &Downloads) -> Result<TestcaseFiles, FetchError> {
        Ok(TestcaseFiles {
            input: self.input.prepare(downloads)?,
            output: self.output.prepare(downloads)?,
        })
    }
}
