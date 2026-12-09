use serde_json::{json, Value};

use crate::query::presentation::human;

use super::Error;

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
        let invalid = || Error::bad("Invalid cursor. Copy next_cursor from a successful page.");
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
    fn row(&self, position: usize, compact: bool) -> (&'static str, Value);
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
}

impl Frame<'_> {
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let value = json!({
            "ok": true,
            "snapshot": self.snapshot,
            "data": self.data,
            "evidence_id": self.evidence_id,
        });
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
        let start = cursor.offset;
        if start > end || (start == end && start != 0) {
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
        }
        .best()
    }
}

impl Page<'_> {
    fn render(&mut self, count: usize) -> Value {
        for ordinal in self.cached.len()..count {
            let position = self.start + ordinal;
            let (section, row) = self.rows.row(position, self.compact);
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
        let next = self.start + count;
        let omitted_allocated =
            self.remaining_allocated - count.checked_sub(1).map_or(0, |last| self.cached[last].2);
        let mut rest = json!({
            "count": self.rows.len() - next,
            "allocated": omitted_allocated,
            "allocated_h": human(omitted_allocated),
        });
        self.rows.rest_details(next, &mut rest);
        let mut value = json!({
            "ok": true,
            "snapshot": self.frame.snapshot,
            "data": data,
            "rest": rest,
            "truncated": next < self.end,
            "evidence_id": self.frame.evidence_id,
        });
        if next < self.end {
            self.cursor.offset = next;
            value["next_cursor"] = json!(self.cursor.encode());
        }
        value
    }

    fn best(mut self) -> Result<Vec<u8>, Error> {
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
