use std::sync::Arc;
use std::fmt::{Display, Formatter};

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
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub struct Testcase {
    pub id: String,
    // shared so a background pipe writer can hold it without copying,
    //  Arc<String> (unlike Arc<str>) deserializes without copying the bytes
    pub input: Arc<String>,
    pub output: String,
}

// inputs and outputs can be megabytes, don't print them in debug logs
impl std::fmt::Debug for Testcase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Testcase")
            .field("id", &self.id)
            .field("input_len", &self.input.len())
            .field("output_len", &self.output.len())
            .finish()
    }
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
