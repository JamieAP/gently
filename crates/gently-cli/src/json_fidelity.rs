//! Parse arbitrary JSON without rounding numbers or treating user keys as
//! serde_json's internal number/raw-value transport markers.
use anyhow::{bail, Result};
use serde_json::{Map, Number, Value};

const MAX_DEPTH: usize = 128;

pub fn parse(input: &str) -> Result<Value> {
    let mut parser = Parser::new(input);
    let value = parser.parse_value(MAX_DEPTH)?;
    parser.skip_ws();
    if !parser.is_eof() {
        bail!("trailing characters in JSON input");
    }
    Ok(value)
}

pub fn parse_bytes(input: &[u8]) -> Result<Value> {
    parse(std::str::from_utf8(input)?)
}

struct Parser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self, remaining: usize) -> Result<Value> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(remaining),
            Some(b'[') => self.parse_array(remaining),
            Some(b'"') => Ok(Value::String(self.parse_string()?)),
            Some(b't') => self.parse_literal(b"true", Value::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", Value::Bool(false)),
            Some(b'n') => self.parse_literal(b"null", Value::Null),
            Some(b'-' | b'0'..=b'9') => Ok(Value::Number(self.parse_number()?)),
            Some(_) => bail!("unexpected token in JSON input"),
            None => bail!("unexpected end of JSON input"),
        }
    }

    fn parse_object(&mut self, remaining: usize) -> Result<Value> {
        if remaining == 0 {
            bail!("JSON recursion limit exceeded");
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = Map::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                bail!("expected string key in JSON object");
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                bail!("expected ':' after JSON object key");
            }
            self.pos += 1;
            let value = self.parse_value(remaining - 1)?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Value::Object(map));
                }
                _ => bail!("expected ',' or '}}' in JSON object"),
            }
        }
    }

    fn parse_array(&mut self, remaining: usize) -> Result<Value> {
        if remaining == 0 {
            bail!("JSON recursion limit exceeded");
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            let value = self.parse_value(remaining - 1)?;
            items.push(value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => bail!("expected ',' or ']' in JSON array"),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        let start = self.pos;
        self.pos += 1; // opening '"'
        while let Some(byte) = self.peek() {
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(serde_json::from_str(&self.input[start..self.pos])?);
                }
                b'\\' => {
                    self.pos += 1;
                    if self.is_eof() {
                        bail!("unterminated escape in JSON string");
                    }
                    self.pos += 1;
                }
                _ => self.pos += 1,
            }
        }
        bail!("unterminated JSON string");
    }

    fn parse_number(&mut self) -> Result<Number> {
        let start = self.pos;
        while let Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') = self.peek() {
            self.pos += 1;
        }
        Ok(serde_json::from_str(&self.input[start..self.pos])?)
    }

    fn parse_literal(&mut self, expected: &[u8], value: Value) -> Result<Value> {
        if self.bytes[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Ok(value)
        } else {
            bail!("invalid JSON literal");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_marker_keys_remain_literal_objects_at_every_depth() {
        let value = parse(
            r#"{"nested":[{"$serde_json::private::Number":"literal","other":true},{"$serde_json::private::RawValue":"literal"},{"$serde_json::private::Number":"42"}]}"#,
        )
        .unwrap();
        assert_eq!(
            value["nested"][0]["$serde_json::private::Number"],
            "literal"
        );
        assert_eq!(value["nested"][0]["other"], true);
        assert_eq!(
            value["nested"][1]["$serde_json::private::RawValue"],
            "literal"
        );
        assert_eq!(value["nested"][2]["$serde_json::private::Number"], "42");
    }

    #[test]
    fn arbitrary_precision_numbers_and_escapes_are_preserved() {
        let value = parse(
            r#"{"cost":1.139612345678901234567890123456789,"text":"a\"b\\c\u0041\uD83D\uDE00"}"#,
        )
        .unwrap();
        assert_eq!(
            value["cost"].to_string(),
            "1.139612345678901234567890123456789"
        );
        assert_eq!(value["text"], "a\"b\\cA\u{1F600}");
    }

    #[test]
    fn malformed_trailing_and_excessively_nested_json_are_rejected() {
        for input in [
            "{",
            "{\"number\":01}",
            "[true] false",
            "{\"x\":NaN}",
            "[1,]",
            "{\"a\":1,}",
            "\"unterminated\\",
            "\"raw\nnewline\"",
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
        let nested = format!("{}null{}", "[".repeat(256), "]".repeat(256));
        assert!(parse(&nested).is_err());
    }
}
