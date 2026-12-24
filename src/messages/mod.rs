use serde::Deserialize;
use serde::de::value::MapAccessDeserializer;
use serde::de::{MapAccess, Visitor};
use std::fmt::{Debug, Display, Formatter};
use std::sync::Arc;

pub mod handler;

#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationLanguage {
    C,
    Cpp,
    Python,
    Rust,
    Java,
    Go,
    GnuAsmX86Linux,
    #[serde(rename = "ocaml")]
    OCaml,
}

impl Display for EvaluationLanguage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self)
    }
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct CheckerData {
    pub script: String,
    pub language: EvaluationLanguage,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct BatchEvaluation {
    pub id: u64,
    pub code: String,
    pub language: EvaluationLanguage,
    pub testcases: Vec<Testcase>,
    pub time_limit: u32,
    pub memory_limit: u32,
    pub evaluate_all: bool,
    pub checker: Option<CheckerData>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct InteractiveEvaluation {
    pub id: u64,
    pub code: String,
    pub language: EvaluationLanguage,
    pub testcases: Vec<Testcase>,
    pub time_limit: u32,
    pub memory_limit: u32,
    pub evaluate_all: bool,
    pub checker: CheckerData,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct OutputOnlyEvaluation {
    pub id: u64,
    pub output: String,
    pub testcase: Testcase,
    pub checker: Option<CheckerData>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub enum Evaluation {
    Batch(BatchEvaluation),
    Interactive(InteractiveEvaluation),
    OutputOnly(OutputOnlyEvaluation),
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct EvaluationMeta {
    pub output_queue: String,
    pub evaluation: Evaluation,
}

impl Evaluation {
    pub fn get_evaluation_id(&self) -> u64 {
        match self {
            Evaluation::Batch(BatchEvaluation { id, .. })
            | Evaluation::Interactive(InteractiveEvaluation { id, .. })
            | Evaluation::OutputOnly(OutputOnlyEvaluation { id, .. }) => *id,
        }
    }

    /// Files that have to be downloaded, in the order they are needed.
    pub fn get_remote_files(&self) -> Vec<RemoteFile> {
        let data: Vec<&TestcaseData> = match self {
            Evaluation::Batch(BatchEvaluation { testcases, .. }) => testcases
                .iter()
                .flat_map(|testcase| [&testcase.input, &testcase.output])
                .collect(),
            // the interactor decides the verdict, expected outputs aren't used
            Evaluation::Interactive(InteractiveEvaluation { testcases, .. }) => {
                testcases.iter().map(|testcase| &testcase.input).collect()
            }
            Evaluation::OutputOnly(OutputOnlyEvaluation { testcase, .. }) => {
                vec![&testcase.input, &testcase.output]
            }
        };

        data.into_iter()
            .filter_map(|data| match data {
                TestcaseData::Remote(file) => Some(RemoteFile::clone(file)),
                TestcaseData::Inline(_) => None,
            })
            .collect()
    }
}

/// A file the evaluator downloads itself, used for testcases.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub struct RemoteFile {
    pub url: String,
    // identifies the content, the same key must never be used for different content
    pub cache_key: String,
    // hex, checked after downloading if present
    #[serde(default)]
    pub sha256: Option<String>,
}

// signed urls give access to the file, don't print them in debug logs
impl Debug for RemoteFile {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteFile")
            .field("cache_key", &self.cache_key)
            .finish_non_exhaustive()
    }
}

/// Either the content itself (a JSON string) or a link to it (a JSON object).
#[derive(Clone, serde::Serialize)]
#[serde(untagged)]
pub enum TestcaseData {
    // shared so a background pipe writer can hold it without copying
    Inline(Arc<String>),
    Remote(Box<RemoteFile>),
}

// inputs and outputs can be megabytes, don't print them in debug logs
impl Debug for TestcaseData {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            TestcaseData::Inline(data) => write!(f, "Inline({} bytes)", data.len()),
            TestcaseData::Remote(file) => file.fmt(f),
        }
    }
}

// written by hand because #[serde(untagged)] would make another copy of inline data
impl<'de> serde::Deserialize<'de> for TestcaseData {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DataVisitor;

        impl<'de> Visitor<'de> for DataVisitor {
            type Value = TestcaseData;

            fn expecting(&self, f: &mut Formatter) -> std::fmt::Result {
                f.write_str("a string or a link to a file")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                self.visit_string(value.to_string())
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(TestcaseData::Inline(Arc::new(value)))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RemoteFile::deserialize(MapAccessDeserializer::new(map))
                    .map(|file| TestcaseData::Remote(Box::new(file)))
            }
        }

        deserializer.deserialize_any(DataVisitor)
    }
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct Testcase {
    pub id: String,
    pub input: TestcaseData,
    pub output: TestcaseData,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub enum SystemMessage {
    Exit,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub enum Message {
    BeginEvaluation(EvaluationMeta),
    System(SystemMessage),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn testcase_data_can_be_inline_or_a_link() {
        let testcase: Testcase = serde_json::from_str(
            r#"{
                "id": "1",
                "input": "1 2\n\u0161",
                "output": { "url": "http://storage/a?Signature=secret", "cache_key": "a" }
            }"#,
        )
        .unwrap();

        assert!(matches!(&testcase.input, TestcaseData::Inline(data) if data.as_str() == "1 2\n\u{161}"));
        assert!(matches!(&testcase.output, TestcaseData::Remote(file) if file.cache_key == "a" && file.sha256.is_none()));

        let debug = format!("{testcase:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(!debug.contains("1 2"), "{debug}");
    }

    #[test]
    fn other_testcase_data_is_rejected() {
        for data in ["1", "null", "[]", r#"{ "url": "http://storage/a" }"#] {
            assert!(serde_json::from_str::<TestcaseData>(data).is_err(), "{data}");
        }
    }
}
