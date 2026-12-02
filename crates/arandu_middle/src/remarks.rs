//! Structured, side-channel optimization remarks (`RFC 0025`).
//!
//! Pure in-memory diagnostics emitted optionally by AMIR optimization passes
//! and backend codegen. Remarks never participate in Salsa incremental hashing
//! or perform direct filesystem I/O.

use std::fmt::Write as _;

use smallvec::SmallVec;
use smol_str::SmolStr;

use crate::{Span, SymbolId};

/// Classification of an optimization remark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RemarkKind {
    /// An optimization succeeded.
    Passed,
    /// An eligible opportunity was skipped or blocked for a specific reason.
    Missed,
    /// Summary telemetry / analysis facts (e.g. cache hits, loop counts).
    Analysis,
}

impl RemarkKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Missed => "missed",
            Self::Analysis => "analysis",
        }
    }
}

/// Typed structured metric attached to an [`OptimizationRemark`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetricValue {
    Int(i64),
    Uint(u64),
    Bool(bool),
    Text(SmolStr),
}

impl MetricValue {
    fn write_text(&self, out: &mut String) {
        match self {
            Self::Int(v) => {
                let _ = write!(out, "{v}");
            }
            Self::Uint(v) => {
                let _ = write!(out, "{v}");
            }
            Self::Bool(v) => {
                let _ = write!(out, "{v}");
            }
            Self::Text(v) => out.push_str(v),
        }
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Self::Int(v) => {
                let _ = write!(out, "{v}");
            }
            Self::Uint(v) => {
                let _ = write!(out, "{v}");
            }
            Self::Bool(v) => {
                let _ = write!(out, "{v}");
            }
            Self::Text(v) => write_json_str(out, v),
        }
    }
}

/// One structured remark produced during optimization or code generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptimizationRemark {
    pub pass_name: &'static str,
    pub kind: RemarkKind,
    pub span: Span,
    pub symbol: Option<SymbolId>,
    pub function_name: Option<SmolStr>,
    pub message: String,
    pub cost: Option<u32>,
    pub threshold: Option<u32>,
    pub metadata: SmallVec<[(&'static str, MetricValue); 4]>,
}

/// Selects which remark categories are rendered or exported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RemarkFilter {
    pub include_passed: bool,
    pub include_missed: bool,
    pub include_analysis: bool,
}

impl RemarkFilter {
    #[must_use]
    pub const fn all() -> Self {
        Self {
            include_passed: true,
            include_missed: true,
            include_analysis: true,
        }
    }

    #[must_use]
    pub const fn passed_only() -> Self {
        Self {
            include_passed: true,
            include_missed: false,
            include_analysis: false,
        }
    }

    #[must_use]
    pub const fn missed_only() -> Self {
        Self {
            include_passed: false,
            include_missed: true,
            include_analysis: false,
        }
    }

    #[must_use]
    pub const fn any(self) -> bool {
        self.include_passed || self.include_missed || self.include_analysis
    }

    #[must_use]
    pub const fn matches(self, kind: RemarkKind) -> bool {
        match kind {
            RemarkKind::Passed => self.include_passed,
            RemarkKind::Missed => self.include_missed,
            RemarkKind::Analysis => self.include_analysis,
        }
    }
}

/// Output format for CLI remark printing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemarkFormat {
    #[default]
    Text,
    Json,
}

/// Deterministic in-memory accumulator for [`OptimizationRemark`] entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemarkCollector {
    remarks: Vec<OptimizationRemark>,
}

impl RemarkCollector {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, remark: OptimizationRemark) {
        self.remarks.push(remark);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_passed(
        &mut self,
        pass_name: &'static str,
        span: Span,
        symbol: Option<SymbolId>,
        function_name: Option<SmolStr>,
        message: impl Into<String>,
        cost: Option<u32>,
        threshold: Option<u32>,
        metadata: SmallVec<[(&'static str, MetricValue); 4]>,
    ) {
        self.push(OptimizationRemark {
            pass_name,
            kind: RemarkKind::Passed,
            span,
            symbol,
            function_name,
            message: message.into(),
            cost,
            threshold,
            metadata,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_missed(
        &mut self,
        pass_name: &'static str,
        span: Span,
        symbol: Option<SymbolId>,
        function_name: Option<SmolStr>,
        message: impl Into<String>,
        cost: Option<u32>,
        threshold: Option<u32>,
        metadata: SmallVec<[(&'static str, MetricValue); 4]>,
    ) {
        self.push(OptimizationRemark {
            pass_name,
            kind: RemarkKind::Missed,
            span,
            symbol,
            function_name,
            message: message.into(),
            cost,
            threshold,
            metadata,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_analysis(
        &mut self,
        pass_name: &'static str,
        span: Span,
        symbol: Option<SymbolId>,
        function_name: Option<SmolStr>,
        message: impl Into<String>,
        cost: Option<u32>,
        threshold: Option<u32>,
        metadata: SmallVec<[(&'static str, MetricValue); 4]>,
    ) {
        self.push(OptimizationRemark {
            pass_name,
            kind: RemarkKind::Analysis,
            span,
            symbol,
            function_name,
            message: message.into(),
            cost,
            threshold,
            metadata,
        });
    }

    #[must_use]
    pub fn remarks(&self) -> &[OptimizationRemark] {
        &self.remarks
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.remarks.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.remarks.len()
    }

    #[must_use]
    pub fn filtered(&self, filter: RemarkFilter) -> Vec<&OptimizationRemark> {
        self.remarks
            .iter()
            .filter(|r| filter.matches(r.kind))
            .collect()
    }

    /// Renders matching remarks as human-readable lines.
    #[must_use]
    pub fn render_text(&self, filter: RemarkFilter) -> String {
        let mut out = String::new();
        for remark in self.filtered(filter) {
            let func = remark.function_name.as_deref().unwrap_or("<anonymous>");
            let _ = write!(
                out,
                "[remark:{}][{}] {}: {}",
                remark.kind.as_str(),
                remark.pass_name,
                func,
                remark.message
            );
            if let Some(cost) = remark.cost {
                let _ = write!(out, " (cost={cost}");
                if let Some(threshold) = remark.threshold {
                    let _ = write!(out, ", threshold={threshold}");
                }
                out.push(')');
            } else if let Some(threshold) = remark.threshold {
                let _ = write!(out, " (threshold={threshold})");
            }
            for (k, v) in &remark.metadata {
                let _ = write!(out, " [{k}=");
                v.write_text(&mut out);
                out.push(']');
            }
            out.push('\n');
        }
        out
    }

    /// Renders matching remarks as a deterministic JSON array.
    #[must_use]
    pub fn render_json(&self, filter: RemarkFilter) -> String {
        let mut out = String::from("[\n");
        let items = self.filtered(filter);
        for (i, remark) in items.iter().enumerate() {
            if i > 0 {
                out.push_str(",\n");
            }
            out.push_str("  {\"pass\":");
            write_json_str(&mut out, remark.pass_name);
            out.push_str(",\"kind\":");
            write_json_str(&mut out, remark.kind.as_str());
            out.push_str(",\"function\":");
            match &remark.function_name {
                Some(name) => write_json_str(&mut out, name),
                None => out.push_str("null"),
            }
            let _ = write!(
                out,
                ",\"span\":{{\"file_id\":{},\"start\":{},\"end\":{}}}",
                remark.span.file_id, remark.span.start, remark.span.end
            );
            out.push_str(",\"message\":");
            write_json_str(&mut out, &remark.message);
            if let Some(cost) = remark.cost {
                let _ = write!(out, ",\"cost\":{cost}");
            }
            if let Some(threshold) = remark.threshold {
                let _ = write!(out, ",\"threshold\":{threshold}");
            }
            out.push_str(",\"metadata\":{");
            for (mi, (k, v)) in remark.metadata.iter().enumerate() {
                if mi > 0 {
                    out.push(',');
                }
                write_json_str(&mut out, k);
                out.push(':');
                v.write_json(&mut out);
            }
            out.push_str("}}");
        }
        if !items.is_empty() {
            out.push('\n');
        }
        out.push(']');
        out
    }
}

fn write_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use smallvec::smallvec;

    #[test]
    fn collector_filters_and_renders_text_and_json_deterministically() {
        let mut collector = RemarkCollector::new();
        collector.record_passed(
            "inlining",
            Span::new(1, 10, 20),
            Some(SymbolId::new(1, 2)),
            Some(SmolStr::new_static("main")),
            "inlined call to helper",
            Some(4),
            Some(40),
            smallvec![("callee", MetricValue::Text(SmolStr::new_static("helper")))],
        );
        collector.record_missed(
            "licm",
            Span::new(1, 30, 40),
            None,
            Some(SmolStr::new_static("loop_fn")),
            "loop has multiple outside predecessors",
            None,
            None,
            smallvec![("predecessors", MetricValue::Uint(2))],
        );

        assert_eq!(collector.len(), 2);
        let text = collector.render_text(RemarkFilter::passed_only());
        assert!(text.contains("[remark:passed][inlining] main: inlined call to helper"));
        assert!(text.contains("(cost=4, threshold=40)"));
        assert!(!text.contains("[remark:missed]"));

        let json = collector.render_json(RemarkFilter::all());
        assert!(json.contains("\"pass\":\"inlining\""));
        assert!(json.contains("\"kind\":\"passed\""));
        assert!(json.contains("\"callee\":\"helper\""));
        assert!(json.contains("\"pass\":\"licm\""));
        assert!(json.contains("\"predecessors\":2"));
    }
}
