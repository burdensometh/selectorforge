use super::binary::{Decoder, Encoder};
use crate::posting::{Action, Event, Term};
use crate::primary::{
    Check, Fields, Key, MAX_BODY, MAX_FIELD, MAX_KEY, MAX_TERMS, MAX_VALUE, Row, Version,
};
use crate::{Error, Result};

pub(crate) fn key(encoder: &mut Encoder, key: &Key) -> Result<()> {
    encoder.string(key.namespace())?;
    encoder.string(key.id())
}

pub(crate) fn read_key(decoder: &mut Decoder<'_>) -> Result<Key> {
    Key::new(decoder.string(MAX_KEY)?, decoder.string(MAX_KEY)?)
        .map_err(|error| error.stored("row key"))
}

pub(crate) fn row(encoder: &mut Encoder, value: Option<&Row>) -> Result<()> {
    let Some(row) = value else {
        encoder.u8(0);
        return Ok(());
    };
    row.validate()?;
    encoder.u8(1);
    encoder.sized(row.fields.term_count())?;
    for (field, value) in row.fields.terms() {
        encoder.string(field)?;
        encoder.string(value)?;
    }
    encoder.string(&row.body)
}

pub(crate) fn read_row(decoder: &mut Decoder<'_>, key: &Key) -> Result<Option<Row>> {
    match decoder.u8()? {
        0 => Ok(None),
        1 => {
            let count = decoder.sized(MAX_TERMS)?;
            let mut terms = Vec::with_capacity(count);
            for _ in 0..count {
                let term = (decoder.string(MAX_FIELD)?, decoder.string(MAX_VALUE)?);
                if terms.last().is_some_and(|previous| previous >= &term) {
                    return Err(Error::Corrupt("non-canonical row attributes".into()));
                }
                terms.push(term);
            }
            let fields = Fields::from_pairs(terms).map_err(|error| error.stored("row attribute"))?;
            let body = decoder.string(MAX_BODY)?;
            Row::new(key.clone(), fields, body).map(Some).map_err(|error| error.stored("row"))
        }
        _ => Err(Error::Corrupt("invalid row presence marker".into())),
    }
}

pub(crate) fn version(key_value: &Key, value: &Version) -> Result<Vec<u8>> {
    let mut encoder = Encoder::default();
    key(&mut encoder, key_value)?;
    encoder.u64(value.seq);
    row(&mut encoder, value.row.as_ref())?;
    Ok(encoder.finish())
}

pub(crate) fn read_version(payload: &[u8]) -> Result<(Key, Version)> {
    let mut decoder = Decoder::new(payload);
    let key = read_key(&mut decoder)?;
    let seq = decoder.u64()?;
    let row = read_row(&mut decoder, &key)?;
    decoder.finish()?;
    Ok((key, Version { seq, row }))
}

pub(crate) fn fields(encoder: &mut Encoder, value: &Fields) -> Result<()> {
    encoder.sized(value.term_count())?;
    for (field, value) in value.terms() {
        encoder.string(field)?;
        encoder.string(value)?;
    }
    Ok(())
}

pub(crate) fn read_fields(decoder: &mut Decoder<'_>, max: usize) -> Result<Fields> {
    let count = decoder.sized(max)?;
    let mut terms = Vec::with_capacity(count.min(max));
    for _ in 0..count {
        let term = (decoder.string(MAX_FIELD)?, decoder.string(MAX_VALUE)?);
        if terms.last().is_some_and(|previous| previous >= &term) {
            return Err(Error::Corrupt("non-canonical patch attributes".into()));
        }
        terms.push(term);
    }
    let fields = Fields::from_pairs(terms).map_err(|error| error.stored("patch attributes"))?;
    Ok(fields)
}

pub(crate) fn check(encoder: &mut Encoder, value: Check) {
    match value {
        Check::Any => encoder.u8(0),
        Check::Missing => encoder.u8(1),
        Check::At(seq) => {
            encoder.u8(2);
            encoder.u64(seq);
        }
    }
}

pub(crate) fn read_check(decoder: &mut Decoder<'_>) -> Result<Check> {
    match decoder.u8()? {
        0 => Ok(Check::Any),
        1 => Ok(Check::Missing),
        2 => Ok(Check::At(decoder.u64()?)),
        _ => Err(Error::Corrupt("invalid write precondition".into())),
    }
}

pub(crate) fn event(encoder: &mut Encoder, event: &Event) -> Result<()> {
    event.validate()?;
    key(encoder, &event.key)?;
    encoder.string(event.term.field())?;
    encoder.string(event.term.value())?;
    encoder.u64(event.seq);
    match event.action {
        Action::Add => encoder.u8(1),
        Action::Remove => encoder.u8(2),
    }
    Ok(())
}

pub(crate) fn read_event(decoder: &mut Decoder<'_>) -> Result<Event> {
    let key = read_key(decoder)?;
    let field = decoder.string(MAX_FIELD)?;
    let value = decoder.string(MAX_VALUE)?;
    let term = Term::new(key.namespace(), &field, &value).map_err(|error| error.stored("posting term"))?;
    let seq = decoder.u64()?;
    let action = match decoder.u8()? {
        1 => Action::Add,
        2 => Action::Remove,
        _ => return Err(Error::Corrupt("invalid posting action".into())),
    };
    let event = Event { key, term, seq, action };
    event.validate()?;
    Ok(event)
}

pub(crate) fn event_bytes(event_value: &Event) -> Result<Vec<u8>> {
    let mut encoder = Encoder::default();
    event(&mut encoder, event_value)?;
    Ok(encoder.finish())
}

pub(crate) fn read_event_bytes(payload: &[u8]) -> Result<Event> {
    let mut decoder = Decoder::new(payload);
    let event = read_event(&mut decoder)?;
    decoder.finish()?;
    Ok(event)
}
