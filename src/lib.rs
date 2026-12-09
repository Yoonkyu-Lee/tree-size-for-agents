//! tsa: LLM 에이전트용 디스크 용량 인덱스. 모듈 경계가 곧 소유권이다 (README 참고).
pub mod cli;
pub mod diff;
pub mod drives;
pub mod index;
pub mod insights;
pub mod job;
pub mod journal;
pub mod mcp;
pub mod placement;
pub mod query;
pub mod scan;
pub mod serve;
