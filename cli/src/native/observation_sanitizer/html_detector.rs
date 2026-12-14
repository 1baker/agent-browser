use super::{
    mask_spans,
    site_detector::{validate_spans, SiteDetector, Span, UNMASKABLE},
    suggestion_queue::Finding,
};
use lol_html::{
    doc_text,
    html_content::{ContentType, TextType},
    rewrite_str, RewriteStrSettings,
};
use std::{borrow::Cow, io};

fn rewrite_nodes(
    html: &str,
    mut visit: impl FnMut(&str) -> Result<Option<String>, &'static str>,
) -> Result<String, &'static str> {
    let mut node = String::new();
    let mut failure = UNMASKABLE;
    let settings = RewriteStrSettings::new().append_document_content_handler(doc_text!(|chunk| {
        node.push_str(chunk.as_str());
        if !chunk.last_in_text_node() {
            chunk.remove();
            return Ok(());
        }

        let raw = std::mem::take(&mut node);
        let decode_entities = matches!(chunk.text_type(), TextType::Data | TextType::RCData);
        let decoded = if decode_entities {
            html_escape::decode_html_entities(&raw)
        } else {
            Cow::Borrowed(raw.as_str())
        };
        let replacement = visit(&decoded).map_err(|error| {
            failure = error;
            io::Error::other(error)
        })?;
        match replacement {
            Some(masked) if decode_entities => chunk.replace(&masked, ContentType::Text),
            Some(masked) => chunk.replace(&masked, ContentType::Html),
            None => chunk.replace(&raw, ContentType::Html),
        }
        Ok(())
    }));
    rewrite_str(html, settings).map_err(|_| failure)
}

pub(super) fn mask_html(
    detector: &dyn SiteDetector,
    site: &str,
    html: &str,
    findings: &mut Vec<Finding>,
) -> Result<String, &'static str> {
    let mut joined = String::new();
    let mut node_ends = Vec::new();
    rewrite_nodes(html, |text| {
        joined.push_str(text);
        node_ends.push(joined.len());
        Ok(None)
    })?;

    let spans = detector.detect(site, &joined)?;
    validate_spans(&joined, &spans)?;
    let mut node_spans: Vec<Vec<Span>> = (0..node_ends.len()).map(|_| Vec::new()).collect();
    for span in spans {
        let index = node_ends.partition_point(|end| *end <= span.start);
        if node_ends[index] < span.end {
            return Err(UNMASKABLE);
        }
        let start = if index == 0 { 0 } else { node_ends[index - 1] };
        node_spans[index].push(Span {
            start: span.start - start,
            end: span.end - start,
            kind: span.kind,
        });
    }

    let mut contextual = node_spans.into_iter();
    rewrite_nodes(html, |text| {
        let mut spans = contextual.next().ok_or(UNMASKABLE)?;
        let local = detector.detect(site, text)?;
        validate_spans(text, &local)?;
        spans.extend(local);
        spans.sort_by_key(|span| (span.start, span.end, span.kind.as_str()));
        spans.dedup_by(|a, b| {
            a.start == b.start && a.end == b.end && a.kind.as_str() == b.kind.as_str()
        });
        if spans.is_empty() {
            return Ok(None);
        }
        validate_spans(text, &spans).map_err(|_| UNMASKABLE)?;
        Ok(Some(mask_spans(text, spans, findings)))
    })
}
