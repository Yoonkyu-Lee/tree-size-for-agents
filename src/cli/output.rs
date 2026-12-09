use serde_json::{json, Map, Value};

use crate::query::presentation::human;

use super::{budget, Error};

pub struct Cursor {
    pub snapshot: String,
    pub fingerprint: u64,
    pub offset: usize,
}

impl Cursor {
    pub fn encode(&self) -> String {
        format!("{}.{}.{}", self.snapshot, self.fingerprint, self.offset)
    }

    pub fn decode(token: &str) -> Result<Self, Error> {
        let invalid =
            || Error::bad("Invalid cursor. Copy page.next_cursor from a successful page.");
        let mut parts = token.rsplitn(3, '.');
        let offset = parts
            .next()
            .and_then(|part| part.parse().ok())
            .filter(|&offset| offset > 0)
            .ok_or_else(invalid)?;
        let fingerprint = parts
            .next()
            .and_then(|part| part.parse().ok())
            .ok_or_else(invalid)?;
        let snapshot = parts
            .next()
            .filter(|part| !part.is_empty())
            .ok_or_else(invalid)?
            .to_owned();
        Ok(Self {
            snapshot,
            fingerprint,
            offset,
        })
    }
}

pub struct Frame<'a> {
    pub snapshot: Value,
    pub data: Value,
    pub max_bytes: usize,
    pub pretty: bool,
    pub evidence_id: Option<&'a str>,
}

pub trait Rows {
    fn len(&self) -> usize;
    fn allocated(&self, position: usize) -> u64;
    fn row(&self, position: usize, location_limit: usize) -> (&'static str, Value);
    fn rest_details(&self, _next: usize, _rest: &mut Value) {}
}

struct Page<'a> {
    frame: Frame<'a>,
    rows: &'a dyn Rows,
    cached: Vec<(&'static str, Value, u64)>,
    start: usize,
    end: usize,
    remaining_allocated: u64,
    cursor: Cursor,
    compact: bool,
    budget_level: usize,
    summary_paging: bool,
    estimated_rows: Option<usize>,
    fields: Map<String, Value>,
}

impl Frame<'_> {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        self.encode_with(Map::new())
    }

    pub fn encode_with(&self, fields: Map<String, Value>) -> Result<Vec<u8>, Error> {
        let mut value = json!({
            "ok": true,
            "snapshot": self.snapshot,
            "data": self.data,
            "evidence_id": self.evidence_id,
        });
        value.as_object_mut().unwrap().extend(fields);
        let bytes = serialize(&value, false)?;
        if bytes.len() > self.max_bytes {
            return Err(minimum(bytes.len()));
        }
        if self.pretty {
            serialize(&value, true)
        } else {
            Ok(bytes)
        }
    }

    pub fn paginate(self, rows: &dyn Rows, end: usize, cursor: Cursor) -> Result<Vec<u8>, Error> {
        self.paginate_with_summary(rows, end, cursor, false)
    }

    pub fn paginate_with_summary(
        self,
        rows: &dyn Rows,
        end: usize,
        cursor: Cursor,
        summary_paging: bool,
    ) -> Result<Vec<u8>, Error> {
        self.paginate_with_fields(rows, end, cursor, summary_paging, Map::new())
    }

    pub fn paginate_with_fields(
        self,
        rows: &dyn Rows,
        end: usize,
        cursor: Cursor,
        summary_paging: bool,
        fields: Map<String, Value>,
    ) -> Result<Vec<u8>, Error> {
        // A report cursor counts the summary as one slot, followed by the detail rows.
        let start = cursor.offset.saturating_sub(usize::from(summary_paging));
        if start > end || (start == end && cursor.offset != 0) {
            return Err(Error::bad("Cursor is outside the available result rows."));
        }
        let remaining_allocated = (start..rows.len())
            .map(|position| rows.allocated(position))
            .sum();
        Page {
            frame: self,
            rows,
            cached: Vec::new(),
            start,
            end,
            remaining_allocated,
            cursor,
            compact: false,
            budget_level: 0,
            summary_paging,
            estimated_rows: None,
            fields,
        }
        .best()
    }
}

impl Page<'_> {
    fn render(&mut self, count: usize) -> Value {
        for ordinal in self.cached.len()..count {
            let position = self.start + ordinal;
            let location_limit = if self.budget_level >= 2 {
                0
            } else if self.compact {
                1
            } else {
                3
            };
            let (section, mut row) = self.rows.row(position, location_limit);
            budget::reduce_row(section, &mut row, self.budget_level);
            let allocated =
                self.cached.last().map_or(0, |row| row.2) + self.rows.allocated(position);
            self.cached.push((section, row, allocated));
        }
        let mut data = self.frame.data.clone();
        for (section, row, _) in &self.cached[..count] {
            data[section]
                .as_array_mut()
                .expect("declared result section")
                .push(row.clone());
        }
        let summary_view = self
            .fields
            .get("view")
            .is_some_and(|view| view == "summary");
        if summary_view {
            data.as_object_mut()
                .unwrap()
                .retain(|_, value| !value.as_array().is_some_and(Vec::is_empty));
        }
        let next = self.start + count;
        let omitted_allocated =
            self.remaining_allocated - count.checked_sub(1).map_or(0, |last| self.cached[last].2);
        let mut rest = json!({
            "count": self.rows.len() - next,
            "allocated": omitted_allocated,
            "allocated_h": human(omitted_allocated),
        });
        self.rows.rest_details(next, &mut rest);
        if summary_view {
            let rest = rest.as_object_mut().unwrap();
            rest.remove("reclaimable_safe");
            rest.remove("reclaimable_needs_review");
        }
        if self.budget_level != 0 {
            budget::reduce_rest(&mut rest, self.budget_level);
        }
        let mut value = json!({"ok": true});
        if summary_view {
            value["view"] = json!("summary");
            if self.budget_level <= 1 {
                value["next"] = self.fields["next"].clone();
            } else if self.fields["next"][0].is_object() {
                value["next"] = json!([self.fields["next"][0]]);
            }
        }
        value["snapshot"] = self.frame.snapshot.clone();
        value["data"] = data;
        value["rest"] = rest;
        value["evidence_id"] = json!(self.frame.evidence_id);
        if self.budget_level == 0 {
            value.as_object_mut().unwrap().extend(
                self.fields
                    .iter()
                    .filter(|(key, _)| !matches!(key.as_str(), "view" | "next"))
                    .map(|(key, value)| (key.clone(), value.clone())),
            );
        }
        let items_left = self.end - next;
        let shortened = self.budget_level != 0 || self.compact;
        let mut page = json!({
            "truncated": items_left != 0 || shortened,
            "items_left": items_left,
            "pages_left": 0,
        });
        if shortened {
            page["details_omitted"] = json!(true);
        }
        if summary_view {
            let first = &self.fields["next"][0];
            if first["tool"].is_string() && self.budget_level == 0 {
                page["shortcut"] = json!({"tool": first["tool"], "arguments": first["arguments"]});
            } else if let Some((_, section)) = first["command"]
                .as_str()
                .and_then(|command| command.rsplit_once(" --only "))
            {
                page["shortcut"] = json!(format!("--only {section}"));
            }
        }
        if next < self.end {
            self.cursor.offset = next + usize::from(self.summary_paging);
            page["next_cursor"] = json!(self.cursor.encode());
            let rows_per_page = if count == 0 {
                self.estimate_rows()
            } else {
                count
            };
            page["pages_left"] = json!(items_left.div_ceil(rows_per_page));
        }
        value["page"] = page;
        value
    }

    fn estimate_rows(&mut self) -> usize {
        if let Some(estimate) = self.estimated_rows {
            return estimate;
        }
        let remaining = self.end - self.start;
        let samples = remaining.min(8);
        let sample_bytes = (0..samples)
            .map(|n| self.rows.row(self.start + n * remaining / samples, 3).1)
            .map(|row| serde_json::to_vec(&row).map_or(0, |bytes| bytes.len() + 1))
            .sum::<usize>();
        let row_bytes = sample_bytes.div_ceil(samples.max(1)).max(1);
        // Subsequent pages omit the summary. Allow space for the envelope and
        // estimate a mix of work, kept and observation rows from the samples.
        let overhead =
            serde_json::to_vec(&self.frame.snapshot).map_or(0, |bytes| bytes.len()) + 700;
        let estimate = (self.frame.max_bytes.saturating_sub(overhead) / row_bytes).max(1);
        self.estimated_rows = Some(estimate);
        estimate
    }

    fn best(mut self) -> Result<Vec<u8>, Error> {
        if self
            .fields
            .get("view")
            .is_some_and(|view| view == "summary")
        {
            return self.best_small(0);
        }
        let min_rows = usize::from(self.start < self.end);
        let limit = self.frame.max_bytes;
        let mut best = serialize(&self.render(min_rows), false)?;
        if best.len() > limit {
            if let Some(sample) = self
                .frame
                .snapshot
                .get_mut("gaps")
                .and_then(|gaps| gaps.get_mut("sample"))
                .and_then(Value::as_array_mut)
            {
                sample.clear();
                best = serialize(&self.render(min_rows), false)?;
            }
        }
        if best.len() > limit {
            self.compact = true;
            self.cached.clear();
            best = serialize(&self.render(min_rows), false)?;
        }
        if best.len() > limit {
            if self.summary_paging {
                return self.best_small(min_rows);
            }
            return Err(minimum(best.len()));
        }
        let available = self.end - self.start;
        let mut accepted = min_rows;
        let mut rejected = available + 1;
        while accepted + 1 < rejected {
            let trial = rejected.min(accepted.saturating_mul(2).max(1));
            let trial = if trial == accepted || trial == rejected {
                accepted + (rejected - accepted) / 2
            } else {
                trial
            };
            let bytes = serialize(&self.render(trial), false)?;
            if bytes.len() > limit {
                rejected = trial;
            } else {
                accepted = trial;
                best = bytes;
            }
        }
        if self.frame.pretty {
            serialize(&self.render(accepted), true)
        } else {
            Ok(best)
        }
    }

    fn best_small(mut self, min_rows: usize) -> Result<Vec<u8>, Error> {
        let has_summary = self.frame.data.get("summary").is_some();
        let count = if has_summary { 0 } else { min_rows };
        for level in 0..=3 {
            self.budget_level = level;
            if level != 0 {
                budget::reduce_frame(&mut self.frame, level);
                self.cached.clear();
            }
            loop {
                let mut page = self.render(count);
                let mut bytes = serialize(&page, false)?;
                if bytes.len() > self.frame.max_bytes
                    && level == 3
                    && page.as_object_mut().unwrap().remove("next").is_some()
                {
                    bytes = serialize(&page, false)?;
                }
                if bytes.len() <= self.frame.max_bytes {
                    return if self.frame.pretty {
                        serialize(&page, true)
                    } else {
                        Ok(bytes)
                    };
                }
                if !has_summary
                    || level != 1
                    || !budget::trim_category(&mut self.frame.data["summary"])
                {
                    break;
                }
            }
        }
        // The final representation consists of bounded snapshot identifiers and scalar totals.
        Err(Error::internal("Could not encode the minimum report page."))
    }
}

fn minimum(bytes: usize) -> Error {
    Error::new(
        "BAD_ARGS",
        format!("The next result requires at least {bytes} bytes."),
        format!("Retry with --max-bytes {bytes} or higher."),
    )
}

pub fn serialize(value: &Value, pretty: bool) -> Result<Vec<u8>, Error> {
    let mut bytes = if pretty {
        serde_json::to_vec_pretty(value)
    } else {
        serde_json::to_vec(value)
    }
    .map_err(|err| Error::internal(err.to_string()))?;
    bytes.push(b'\n');
    Ok(bytes)
}
