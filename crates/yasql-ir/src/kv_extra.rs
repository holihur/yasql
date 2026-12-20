//! Redis sorted-set/geo/HLL/stream/sort command implementations.
use yasql_core::types::SqlResult;
use crate::kv::{
    now_ms, KvStore, KvValue, PendingEntry, RespValue, StreamConsumer, StreamData, StreamEntry, StreamGroup,
};
use crate::kv_data::{
    bulk, eqi, error, fmt_f64, get_hash_field, get_stream, get_string, get_zset, glob_match,
    live_entry_exp, load, load_hash, parse_cursor, parse_f64, parse_i64, parse_u64, save, save_nonempty,
    simple, syntax, upper, wrongtype,
};

fn parse_score(b: &[u8]) -> SqlResult<f64> {
    let s = std::str::from_utf8(b).map_err(|_| error("ERR value is not a valid float"))?;
    let v = s.parse::<f64>().map_err(|_| error("ERR value is not a valid float"))?;
    if v.is_nan() { return Err(error("ERR value is not a valid float")); }
    Ok(v)
}
fn zsort(z: &mut [(Vec<u8>, f64)]) {
    z.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
}
fn zscore_val(z: &[(Vec<u8>, f64)], m: &[u8]) -> Option<f64> {
    z.iter().find(|(x, _)| x == m).map(|(_, s)| *s)
}

pub(crate) fn execute_extra(store: &mut dyn KvStore, name: &str, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    match name {
        "ZADD" => cmd_zadd(store, args),
        "ZREM" => cmd_zrem(store, args),
        "ZSCORE" => cmd_zscore(store, args),
        "ZMSCORE" => cmd_zmscore(store, args),
        "ZCARD" => cmd_zcard(store, args),
        "ZCOUNT" => cmd_zcount(store, args),
        "ZLEXCOUNT" => cmd_zlexcount(store, args),
        "ZINCRBY" => cmd_zincrby(store, args),
        "ZRANGE" => cmd_zrange(store, args, false),
        "ZREVRANGE" => cmd_zrange_rank(store, args, true),
        "ZRANGEBYSCORE" => cmd_zrangebyscore(store, args, false),
        "ZREVRANGEBYSCORE" => cmd_zrangebyscore(store, args, true),
        "ZRANGEBYLEX" => cmd_zrangebylex(store, args, false),
        "ZREVRANGEBYLEX" => cmd_zrangebylex(store, args, true),
        "ZRANGESTORE" => cmd_zrangestore(store, args),
        "ZRANK" => cmd_zrank(store, args, false),
        "ZREVRANK" => cmd_zrank(store, args, true),
        "ZPOPMIN" => cmd_zpop(store, args, true),
        "ZPOPMAX" => cmd_zpop(store, args, false),
        "ZRANDMEMBER" => cmd_zrandmember(store, args),
        "ZREMRANGEBYRANK" => cmd_zremrangebyrank(store, args),
        "ZREMRANGEBYSCORE" => cmd_zremrangebyscore(store, args),
        "ZREMRANGEBYLEX" => cmd_zremrangebylex(store, args),
        "ZUNION" => cmd_zsetop(store, args, ZSetOp::Union, "zunion"),
        "ZUNIONSTORE" => cmd_zsetop_store(store, args, ZSetOp::Union, "zunionstore"),
        "ZINTER" => cmd_zsetop(store, args, ZSetOp::Inter, "zinter"),
        "ZINTERSTORE" => cmd_zsetop_store(store, args, ZSetOp::Inter, "zinterstore"),
        "ZINTERCARD" => cmd_zintercard(store, args),
        "ZDIFF" => cmd_zsetop(store, args, ZSetOp::Diff, "zdiff"),
        "ZDIFFSTORE" => cmd_zsetop_store(store, args, ZSetOp::Diff, "zdiffstore"),
        "ZMPOP" => cmd_zmpop(store, args),
        "ZSCAN" => cmd_zscan(store, args),
        "BZPOPMIN" => cmd_bzpop(store, args, true),
        "BZPOPMAX" => cmd_bzpop(store, args, false),
        "BZMPOP" => cmd_bzmpop(store, args),
        "PFADD" => cmd_pfadd(store, args),
        "PFCOUNT" => cmd_pfcount(store, args),
        "PFMERGE" => cmd_pfmerge(store, args),
        "PFDEBUG" => cmd_pfdebug(store, args),
        "PFSELFTEST" => Ok(simple("OK")),
        "GEOADD" => cmd_geoadd(store, args),
        "GEOPOS" => cmd_geopos(store, args),
        "GEODIST" => cmd_geodist(store, args),
        "GEOHASH" => cmd_geohash(store, args),
        "GEOSEARCH" => cmd_geosearch(store, args),
        "GEOSEARCHSTORE" => cmd_geosearchstore(store, args),
        "GEORADIUS" | "GEORADIUS_RO" | "GEORADIUSBYMEMBER" | "GEORADIUSBYMEMBER_RO" => {
            cmd_georadius(store, name, args)
        }
        "XADD" => cmd_xadd(store, args),
        "XLEN" => cmd_xlen(store, args),
        "XRANGE" => cmd_xrange(store, args, false),
        "XREVRANGE" => cmd_xrange(store, args, true),
        "XDEL" => cmd_xdel(store, args),
        "XTRIM" => cmd_xtrim(store, args),
        "XSETID" => cmd_xsetid(store, args),
        "XREAD" => cmd_xread(store, args),
        "XGROUP" => cmd_xgroup(store, args),
        "XREADGROUP" => cmd_xreadgroup(store, args),
        "XACK" => cmd_xack(store, args),
        "XPENDING" => cmd_xpending(store, args),
        "XCLAIM" => cmd_xclaim(store, args),
        "XAUTOCLAIM" => cmd_xautoclaim(store, args),
        "XINFO" => cmd_xinfo(store, args),
        _ => Err(error(format!("ERR command '{}' is not implemented", name.to_ascii_lowercase()))),
    }
}

// -- sorted sets -----------------------------------------------------------
fn cmd_zadd(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut nx, mut xx, mut gt, mut lt, mut ch, mut incr) = (false, false, false, false, false, false);
    let mut i = 1;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "NX" => nx = true,
            "XX" => xx = true,
            "GT" => gt = true,
            "LT" => lt = true,
            "CH" => ch = true,
            "INCR" => incr = true,
            _ => break,
        }
        i += 1;
    }
    if nx && xx {
        return Err(error("ERR XX and NX options at the same time are not compatible"));
    }
    if (nx && (gt || lt)) || (gt && lt) {
        return Err(error("ERR GT, LT, and/or NX options at the same time are not compatible"));
    }
    if args.len() <= i || !(args.len() - i).is_multiple_of(2) { return Err(syntax()); }
    if incr && args.len() - i != 2 { return Err(error("ERR INCR option supports a single increment-element pair")); }
    let mut pairs = Vec::new();
    let mut j = i;
    while j < args.len() {
        pairs.push((args[j + 1].clone(), parse_score(&args[j])?));
        j += 2;
    }
    let (mut z, exp) = match get_zset(store, &args[0])? {
        Some(x) => x,
        None => (Vec::new(), live_entry_exp(store, &args[0])?),
    };
    let mut added = 0i64;
    let mut changed = 0i64;
    let mut incr_reply: Option<f64> = None;
    for (member, mut score) in pairs {
        let pos = z.iter().position(|(m, _)| m == &member);
        match pos {
            Some(idx) => {
                let old = z[idx].1;
                if nx { if incr { return Ok(RespValue::Bulk(None)); } continue; }
                if incr { score += old; }
                if !score.is_finite() && !score.is_infinite() { return Err(error("ERR resulting score is not a number (NaN)")); }
                if gt && score.partial_cmp(&old) != Some(std::cmp::Ordering::Greater) { if incr { return Ok(RespValue::Bulk(None)); } continue; }
                if lt && score.partial_cmp(&old) != Some(std::cmp::Ordering::Less) { if incr { return Ok(RespValue::Bulk(None)); } continue; }
                if score != old { z[idx].1 = score; changed += 1; }
                if incr { incr_reply = Some(score); }
            }
            None => {
                if xx { if incr { return Ok(RespValue::Bulk(None)); } continue; }
                z.push((member, score));
                added += 1;
                changed += 1;
                if incr { incr_reply = Some(score); }
            }
        }
    }
    zsort(&mut z);
    save(store, &args[0], &KvValue::ZSet(z), exp)?;
    if incr {
        Ok(incr_reply.map(RespValue::Double).unwrap_or(RespValue::Null))
    } else {
        Ok(RespValue::Integer(if ch { changed } else { added }))
    }
}
fn cmd_zrem(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let Some((mut z, exp)) = get_zset(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let before = z.len();
    z.retain(|(m, _)| !args[1..].iter().any(|x| x == m));
    let n = (before - z.len()) as i64;
    save_nonempty(store, &args[0], &KvValue::ZSet(z), exp, false)?;
    Ok(RespValue::Integer(n))
}
fn cmd_zscore(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    Ok(zscore_val(&z, &args[1]).map(RespValue::Double).unwrap_or(RespValue::Null))
}
fn cmd_zmscore(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    Ok(RespValue::Array(Some(args[1..].iter().map(|m| zscore_val(&z, m).map(RespValue::Double).unwrap_or(RespValue::Null)).collect())))
}
fn cmd_zcard(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(RespValue::Integer(get_zset(store, &args[0])?.map(|(z, _)| z.len() as i64).unwrap_or(0)))
}
fn parse_score_bound(b: &[u8]) -> SqlResult<(f64, bool)> {
    let s = std::str::from_utf8(b).map_err(|_| error("ERR min or max is not a float"))?;
    let (excl, s) = if let Some(rest) = s.strip_prefix('(') { (true, rest) } else { (false, s) };
    let lower = s.to_ascii_lowercase();
    let v = match lower.as_str() {
        "-inf" => f64::NEG_INFINITY,
        "+inf" | "inf" => f64::INFINITY,
        _ => s.parse::<f64>().map_err(|_| error("ERR min or max is not a float"))?,
    };
    if v.is_nan() { return Err(error("ERR min or max is not a float")); }
    Ok((v, excl))
}
fn score_in_range(score: f64, min: (f64, bool), max: (f64, bool)) -> bool {
    let lo = if min.1 { score > min.0 } else { score >= min.0 };
    let hi = if max.1 { score < max.0 } else { score <= max.0 };
    lo && hi
}
fn cmd_zcount(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let min = parse_score_bound(&args[1])?;
    let max = parse_score_bound(&args[2])?;
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    Ok(RespValue::Integer(z.iter().filter(|(_, s)| score_in_range(*s, min, max)).count() as i64))
}
fn lex_in_range(m: &[u8], min: &[u8], max: &[u8]) -> SqlResult<bool> {
    let lo = if min == b"-" { true } else if min.starts_with(b"+") { false }
        else if min.first() == Some(&b'[') { m >= &min[1..] }
        else if min.first() == Some(&b'(') { m > &min[1..] }
        else { return Err(error("ERR min or max not valid string range item")); };
    let hi = if max == b"+" { true } else if max.starts_with(b"-") { false }
        else if max.first() == Some(&b'[') { m <= &max[1..] }
        else if max.first() == Some(&b'(') { m < &max[1..] }
        else { return Err(error("ERR min or max not valid string range item")); };
    Ok(lo && hi)
}
fn cmd_zlexcount(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let mut n = 0i64;
    for (m, _) in &z { if lex_in_range(m, &args[1], &args[2])? { n += 1; } }
    Ok(RespValue::Integer(n))
}
fn cmd_zincrby(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let inc = parse_score(&args[1])?;
    let (mut z, exp) = match get_zset(store, &args[0])? { Some(x) => x, None => (Vec::new(), live_entry_exp(store, &args[0])?) };
    let new = match z.iter().find(|(m, _)| m == &args[2]) { Some((_, s)) => *s + inc, None => inc };
    if new.is_nan() { return Err(error("ERR resulting score is not a number (NaN)")); }
    if let Some((_, s)) = z.iter_mut().find(|(m, _)| m == &args[2]) { *s = new; } else { z.push((args[2].clone(), new)); }
    zsort(&mut z);
    save(store, &args[0], &KvValue::ZSet(z), exp)?;
    Ok(RespValue::Double(new))
}
fn zlimit(args: &[Vec<u8>], i: usize) -> SqlResult<(usize, usize)> {
    let off = parse_i64(&args[i + 1])?;
    let cnt = parse_i64(&args[i + 2])?;
    let off = if off < 0 { usize::MAX } else { off as usize };
    Ok((off, if cnt < 0 { usize::MAX } else { cnt as usize }))
}
fn zrange_collect(z: &[(Vec<u8>, f64)], args: &[Vec<u8>], mode: &str, rev: bool, start: usize, limit: Option<(usize, usize)>) -> SqlResult<Vec<(Vec<u8>, f64)>> {
    let mut items = z.to_vec();
    if rev { items.reverse(); }
    let mut out = match mode {
        "BYSCORE" => {
            let min = parse_score_bound(if rev { &args[start + 1] } else { &args[start] })?;
            let max = parse_score_bound(if rev { &args[start] } else { &args[start + 1] })?;
            item_filter(items, |_, s| score_in_range(*s, min, max))
        }
        "BYLEX" => {
            let mut sorted = items;
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            if rev { sorted.reverse(); }
            let min = if rev { &args[start + 1] } else { &args[start] };
            let max = if rev { &args[start] } else { &args[start + 1] };
            let mut v = Vec::new();
            for (m, s) in sorted { if lex_in_range(&m, min, max)? { v.push((m, s)); } }
            v
        }
        _ => {
            let s = parse_i64(&args[start])?;
            let e = parse_i64(&args[start + 1])?;
            let len = items.len() as i64;
            let mut si = if s < 0 { len + s } else { s };
            let mut ei = if e < 0 { len + e } else { e };
            if si < 0 { si = 0; }
            if ei >= len { ei = len - 1; }
            if si > ei || si >= len || ei < 0 { Vec::new() } else { items[si as usize..=ei as usize].to_vec() }
        }
    };
    if let Some((off, cnt)) = limit {
        out = out.into_iter().skip(off).take(cnt).collect();
    }
    Ok(out)
}
fn item_filter(items: Vec<(Vec<u8>, f64)>, f: impl Fn(&[u8], &f64) -> bool) -> Vec<(Vec<u8>, f64)> {
    items.into_iter().filter(|(m, s)| f(m, s)).collect()
}
fn cmd_zrange(store: &mut dyn KvStore, args: &[Vec<u8>], rev_default: bool) -> SqlResult<RespValue> {
    let (mut mode, mut rev, mut withscores, mut limit) = ("RANK".to_string(), rev_default, false, None::<(usize, usize)>);
    let mut i = 3;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "BYSCORE" => { mode = "BYSCORE".into(); i += 1; }
            "BYLEX" => { mode = "BYLEX".into(); i += 1; }
            "REV" => { rev = true; i += 1; }
            "WITHSCORES" => { withscores = true; i += 1; }
            "LIMIT" => {
                if i + 2 >= args.len() { return Err(syntax()); }
                limit = Some(zlimit(args, i)?);
                i += 3;
            }
            _ => return Err(syntax()),
        }
    }
    if limit.is_some() && mode == "RANK" { return Err(error("ERR syntax error, LIMIT is only supported in combination with either BYSCORE or BYLEX")); }
    if mode == "BYLEX" && withscores { return Err(error("ERR syntax error, WITHSCORES not supported in combination with BYLEX")); }
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let items = zrange_collect(&z, args, &mode, rev, 1, limit)?;
    if withscores { return Ok(RespValue::ScorePairs(items)); }
    Ok(RespValue::Array(Some(items.into_iter().map(|(m, _)| bulk(m)).collect())))
}
fn cmd_zrange_rank(store: &mut dyn KvStore, args: &[Vec<u8>], rev: bool) -> SqlResult<RespValue> {
    let mut withscores = false;
    let mut has_limit = false;
    let mut i = 3usize;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "WITHSCORES" => { withscores = true; i += 1; }
            "LIMIT" => {
                if i + 2 >= args.len() { return Err(syntax()); }
                let _ = parse_i64(&args[i + 1])?;
                let _ = parse_i64(&args[i + 2])?;
                has_limit = true;
                i += 3;
            }
            _ => return Err(syntax()),
        }
    }
    if has_limit {
        return Err(error("ERR syntax error, LIMIT is only supported in combination with either BYSCORE or BYLEX"));
    }
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let items = zrange_collect(&z, args, "RANK", rev, 1, None)?;
    if withscores { return Ok(RespValue::ScorePairs(items)); }
    Ok(RespValue::Array(Some(items.into_iter().map(|(m, _)| bulk(m)).collect())))
}
fn cmd_zrangebyscore(store: &mut dyn KvStore, args: &[Vec<u8>], rev: bool) -> SqlResult<RespValue> {
    let (mut withscores, mut limit) = (false, None);
    let mut i = 3;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "WITHSCORES" => { withscores = true; i += 1; }
            "LIMIT" => {
                if i + 2 >= args.len() { return Err(syntax()); }
                limit = Some(zlimit(args, i)?);
                i += 3;
            }
            _ => return Err(syntax()),
        }
    }
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let mut items = if rev {
        let min = parse_score_bound(&args[2])?;
        let max = parse_score_bound(&args[1])?;
        let mut v: Vec<_> = z.into_iter().filter(|(_, s)| score_in_range(*s, min, max)).collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        v
    } else {
        let min = parse_score_bound(&args[1])?;
        let max = parse_score_bound(&args[2])?;
        z.into_iter().filter(|(_, s)| score_in_range(*s, min, max)).collect()
    };
    if let Some((off, cnt)) = limit { items = items.into_iter().skip(off).take(cnt).collect(); }
    if withscores { return Ok(RespValue::ScorePairs(items)); }
    Ok(RespValue::Array(Some(items.into_iter().map(|(m, _)| bulk(m)).collect())))
}
fn cmd_zrangebylex(store: &mut dyn KvStore, args: &[Vec<u8>], rev: bool) -> SqlResult<RespValue> {
    let mut limit = None;
    let mut i = 3;
    while i < args.len() {
        if eqi(&args[i], "LIMIT") {
            if i + 2 >= args.len() { return Err(syntax()); }
            let off = parse_i64(&args[i + 1])?;
            let cnt = parse_i64(&args[i + 2])?;
            limit = Some(if off < 0 { (usize::MAX, 0) } else { (off as usize, if cnt < 0 { usize::MAX } else { cnt as usize }) });
            i += 3;
        } else { return Err(syntax()); }
    }
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let items = zrange_collect(&z, args, "BYLEX", rev, 1, limit)?;
    Ok(RespValue::Array(Some(items.into_iter().map(|(m, _)| bulk(m)).collect())))
}
fn cmd_zrangestore(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut mode, mut rev, mut limit) = ("RANK".to_string(), false, None);
    let mut i = 4;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "BYSCORE" => { mode = "BYSCORE".into(); i += 1; }
            "BYLEX" => { mode = "BYLEX".into(); i += 1; }
            "REV" => { rev = true; i += 1; }
            "LIMIT" => {
                if i + 2 >= args.len() { return Err(syntax()); }
                limit = Some(zlimit(args, i)?);
                i += 3;
            }
            _ => return Err(syntax()),
        }
    }
    if limit.is_some() && mode == "RANK" {
        return Err(error("ERR syntax error, LIMIT is only supported in combination with either BYSCORE or BYLEX"));
    }
    let z = get_zset(store, &args[1])?.map(|(z, _)| z).unwrap_or_default();
    let mut items = zrange_collect(&z, args, &mode, rev, 2, limit)?;
    zsort(&mut items);
    let n = items.len() as i64;
    if items.is_empty() { store.del_raw(&args[0])?; } else { save(store, &args[0], &KvValue::ZSet(items), None)?; }
    Ok(RespValue::Integer(n))
}
fn cmd_zrank(store: &mut dyn KvStore, args: &[Vec<u8>], rev: bool) -> SqlResult<RespValue> {
    let withscore = args.get(2).is_some_and(|a| eqi(a, "WITHSCORE"));
    if args.len() > 3 || (args.len() == 3 && !withscore) { return Err(syntax()); }
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let Some(idx) = z.iter().position(|(m, _)| m == &args[1]) else {
        return Ok(if withscore { RespValue::Array(None) } else { RespValue::Bulk(None) });
    };
    let rank = if rev { z.len() - 1 - idx } else { idx } as i64;
    if withscore { Ok(RespValue::Array(Some(vec![RespValue::Integer(rank), RespValue::Double(z[idx].1)]))) } else { Ok(RespValue::Integer(rank)) }
}
fn cmd_zpop(store: &mut dyn KvStore, args: &[Vec<u8>], min: bool) -> SqlResult<RespValue> {
    let explicit_count = args.get(1).is_some();
    let count = match args.get(1) {
        Some(a) => parse_i64(a).map_err(|_| error("ERR value is out of range, must be positive"))?,
        None => 1,
    };
    if count < 0 { return Err(error("ERR value is out of range, must be positive")); }
    let Some((mut z, exp)) = get_zset(store, &args[0])? else { return Ok(RespValue::Array(Some(vec![]))); };
    let take = (count as usize).min(z.len());
    let mut out = Vec::new();
    for _ in 0..take {
        let idx = if min { 0 } else { z.len() - 1 };
        out.push(z.remove(idx));
    }
    save_nonempty(store, &args[0], &KvValue::ZSet(z), exp, false)?;
    if !explicit_count {
        // Redis returns [member, score] (flat) when no COUNT argument is given,
        // but an array of [member, score] pairs when COUNT is explicit.
        if let Some((m, sc)) = out.first().cloned() {
            return Ok(RespValue::Array(Some(vec![bulk(m), RespValue::Double(sc)])));
        }
    }
    Ok(RespValue::ScorePairs(out))
}
fn cmd_zrandmember(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let withscores = args.get(2).is_some_and(|a| eqi(a, "WITHSCORES"));
    if args.len() > 3 || (args.len() == 3 && !withscores) { return Err(syntax()); }
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let Some(count_b) = args.get(1) else {
        if z.is_empty() { return Ok(RespValue::Bulk(None)); }
        let (m, s) = &z[crate::kv_data::rand_index(z.len())];
        return Ok(if withscores { RespValue::ScorePairs(vec![(m.clone(), *s)]) } else { bulk(m) });
    };
    let n = parse_i64(count_b)?;
    if n == 0 || z.is_empty() { return Ok(RespValue::Array(Some(vec![]))); }
    let mut picked: Vec<&(Vec<u8>, f64)> = Vec::new();
    if n > 0 {
        let take = (n as usize).min(z.len());
        for i in crate::kv_data::rand_unique_indices(z.len(), take) { picked.push(&z[i]); }
    } else {
        for _ in 0..n.unsigned_abs() as usize { picked.push(&z[crate::kv_data::rand_index(z.len())]); }
    }
    if withscores { return Ok(RespValue::ScorePairs(picked.into_iter().map(|(m,s)|(m.clone(),*s)).collect())); }
    Ok(RespValue::Array(Some(picked.into_iter().map(|(m,_)| bulk(m)).collect())))
}
fn cmd_zremrangebyrank(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let start = parse_i64(&args[1])?;
    let stop = parse_i64(&args[2])?;
    let Some((mut z, exp)) = get_zset(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let len = z.len() as i64;
    let mut s = if start < 0 { len + start } else { start };
    let mut e = if stop < 0 { len + stop } else { stop };
    if s < 0 { s = 0; }
    if e >= len { e = len - 1; }
    let n = if s <= e && s < len && e >= 0 { let n = (e - s + 1) as i64; z.drain(s as usize..=e as usize); n } else { 0 };
    save_nonempty(store, &args[0], &KvValue::ZSet(z), exp, false)?;
    Ok(RespValue::Integer(n))
}
fn cmd_zremrangebyscore(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let min = parse_score_bound(&args[1])?;
    let max = parse_score_bound(&args[2])?;
    let Some((mut z, exp)) = get_zset(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let before = z.len();
    z.retain(|(_, s)| !score_in_range(*s, min, max));
    let n = (before - z.len()) as i64;
    save_nonempty(store, &args[0], &KvValue::ZSet(z), exp, false)?;
    Ok(RespValue::Integer(n))
}
fn cmd_zremrangebylex(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let Some((mut z, exp)) = get_zset(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let before = z.len();
    let mut keep = Vec::new();
    for item in z { if !lex_in_range(&item.0, &args[1], &args[2])? { keep.push(item); } }
    z = keep;
    let n = (before - z.len()) as i64;
    save_nonempty(store, &args[0], &KvValue::ZSet(z), exp, false)?;
    Ok(RespValue::Integer(n))
}
#[derive(Clone, Copy)]
enum ZSetOp { Union, Inter, Diff }
fn zsetop(store: &mut dyn KvStore, args: &[Vec<u8>], op: ZSetOp, start: usize, cmd: &str, allow_withscores: bool) -> SqlResult<Vec<(Vec<u8>, f64)>> {
    let n = parse_i64(&args[start])?;
    if n <= 0 {
        return Err(error(format!("ERR at least 1 input key is needed for '{}' command", cmd)));
    }
    let n = n as usize;
    let keys = args.get(start + 1..start + 1 + n).ok_or_else(syntax)?;
    let mut weights = vec![1.0f64; n];
    let mut aggregate = "SUM".to_string();
    let mut i = start + 1 + n;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "WEIGHTS" => {
                if matches!(op, ZSetOp::Diff) { return Err(syntax()); }
                if i + n >= args.len() { return Err(syntax()); }
                for (j, w) in weights.iter_mut().enumerate() {
                    let raw = std::str::from_utf8(&args[i + 1 + j]).ok().and_then(|x| x.parse::<f64>().ok());
                    let Some(v) = raw else { return Err(error("ERR weight value is not a float")); };
                    if v.is_nan() { return Err(error("ERR weight value is not a float")); }
                    *w = v;
                }
                i += 1 + n;
            }
            "AGGREGATE" => {
                if matches!(op, ZSetOp::Diff) { return Err(syntax()); }
                if i + 1 >= args.len() { return Err(syntax()); }
                aggregate = upper(&args[i + 1]);
                if !matches!(aggregate.as_str(), "SUM" | "MIN" | "MAX") { return Err(syntax()); }
                i += 2;
            }
            "WITHSCORES" => { if !allow_withscores { return Err(syntax()); } i += 1; }
            _ => return Err(syntax()),
        }
    }
    let mut maps = Vec::new();
    for k in keys { maps.push(get_zset(store, k)?.map(|(z, _)| z).unwrap_or_default()); }
    let mut out: Vec<(Vec<u8>, f64)> = Vec::new();
    let agg = |vals: &[f64]| match aggregate.as_str() {
        "MIN" => vals.iter().copied().fold(f64::INFINITY, f64::min),
        "MAX" => vals.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        _ => vals.iter().sum(),
    };
    match op {
        ZSetOp::Union => {
            for (idx, z) in maps.iter().enumerate() {
                for (m, s) in z {
                    let v = s * weights[idx];
                    if let Some((_, cur)) = out.iter_mut().find(|(x, _)| x == m) {
                        *cur = agg(&[*cur, v]);
                    } else { out.push((m.clone(), v)); }
                }
            }
        }
        ZSetOp::Inter => {
            if let Some(first) = maps.first() {
                for (m, s) in first {
                    let mut vals = vec![s * weights[0]];
                    let mut all = true;
                    for (idx, z) in maps.iter().enumerate().skip(1) {
                        if let Some((_, s2)) = z.iter().find(|(x, _)| x == m) { vals.push(s2 * weights[idx]); } else { all = false; break; }
                    }
                    if all { out.push((m.clone(), agg(&vals))); }
                }
            }
        }
        ZSetOp::Diff => {
            if let Some(first) = maps.first() {
                for (m, s) in first {
                    if !maps.iter().skip(1).any(|z| z.iter().any(|(x, _)| x == m)) { out.push((m.clone(), *s)); }
                }
            }
        }
    }
    zsort(&mut out);
    Ok(out)
}
fn cmd_zsetop(store: &mut dyn KvStore, args: &[Vec<u8>], op: ZSetOp, cmd: &str) -> SqlResult<RespValue> {
    let withscores = args.iter().any(|a| eqi(a, "WITHSCORES"));
    let out = zsetop(store, args, op, 0, cmd, true)?;
    if withscores { return Ok(RespValue::ScorePairs(out)); }
    Ok(RespValue::Array(Some(out.into_iter().map(|(m, _)| bulk(m)).collect())))
}
fn cmd_zsetop_store(store: &mut dyn KvStore, args: &[Vec<u8>], op: ZSetOp, cmd: &str) -> SqlResult<RespValue> {
    let out = zsetop(store, args, op, 1, cmd, false)?;
    let n = out.len() as i64;
    if out.is_empty() { store.del_raw(&args[0])?; } else { save(store, &args[0], &KvValue::ZSet(out), None)?; }
    Ok(RespValue::Integer(n))
}
fn cmd_zintercard(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let n = parse_i64(&args[0])?;
    if n <= 0 { return Err(error("ERR numkeys should be greater than 0")); }
    let n = n as usize;
    let keys = args.get(1..1 + n).ok_or_else(syntax)?;
    let mut i = 1 + n;
    let mut limit = 0usize;
    while i < args.len() {
        if eqi(&args[i], "LIMIT") && i + 1 < args.len() {
            let v = parse_i64(&args[i + 1])?;
            if v < 0 { return Err(error("ERR LIMIT can't be negative")); }
            limit = v as usize;
            i += 2;
        } else {
            return Err(syntax());
        }
    }
    let mut maps: Vec<Vec<(Vec<u8>, f64)>> = Vec::with_capacity(keys.len());
    for k in keys {
        maps.push(get_zset(store, k)?.map(|(z, _)| z).unwrap_or_default());
    }
    let count = if let Some(first) = maps.first() {
        first.iter().filter(|(m, _)| maps.iter().skip(1).all(|z| z.iter().any(|(x, _)| x == m))).count()
    } else { 0 };
    Ok(RespValue::Integer(if limit > 0 { count.min(limit) as i64 } else { count as i64 }))
}
fn cmd_zmpop(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let n = parse_i64(&args[0])?;
    if n <= 0 { return Err(error("ERR numkeys should be greater than 0")); }
    let keys = args.get(1..1 + n as usize).ok_or_else(syntax)?;
    let mut i = 1 + n as usize;
    if i >= args.len() { return Err(syntax()); }
    let min = match upper(&args[i]).as_str() { "MIN" => true, "MAX" => false, _ => return Err(syntax()) };
    i += 1;
    let mut count = 1usize;
    if i < args.len() {
        if !eqi(&args[i], "COUNT") || i + 1 >= args.len() { return Err(syntax()); }
        let c = parse_i64(&args[i + 1]).map_err(|_| error("ERR count should be greater than 0"))?;
        if c <= 0 { return Err(error("ERR count should be greater than 0")); }
        count = c as usize;
    }
    for k in keys {
        let Some((mut z, exp)) = get_zset(store, k)? else { continue; };
        if z.is_empty() { continue; }
        let take = count.min(z.len());
        let mut out = Vec::new();
        for _ in 0..take {
            let idx = if min { 0 } else { z.len() - 1 };
            out.push(z.remove(idx));
        }
        save_nonempty(store, k, &KvValue::ZSet(z), exp, false)?;
        return Ok(RespValue::Array(Some(vec![bulk(k), RespValue::NestedScorePairs(out)])));
    }
    Ok(RespValue::Array(None))
}
fn cmd_zscan(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let cursor = parse_cursor(&args[1])? as usize;
    let mut pattern: Option<Vec<u8>> = None;
    let mut count_raw = 10i64;
    let mut i = 2;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "MATCH" => { if i + 1 >= args.len() { return Err(syntax()); } pattern = Some(args[i + 1].clone()); i += 2; }
            "COUNT" => { if i + 1 >= args.len() { return Err(syntax()); } count_raw = parse_i64(&args[i + 1])?; i += 2; }
            "NOVALUES" => return Err(error("ERR NOVALUES option can only be used in HSCAN")),
            _ => return Err(syntax()),
        }
    }
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    if count_raw <= 0 { return Err(syntax()); }
    let count = count_raw as usize;
    if cursor >= z.len() { return Ok(RespValue::Array(Some(vec![bulk("0"), RespValue::Array(Some(vec![]))]))); }
    let end = (cursor + count).min(z.len());
    let next = if end < z.len() { end.to_string() } else { "0".to_string() };
    let mut out = Vec::new();
    for (m, s) in &z[cursor..end] {
        if let Some(p) = &pattern { if !glob_match(p, m) { continue; } }
        out.push(bulk(m)); out.push(bulk(fmt_f64(*s)));
    }
    Ok(RespValue::Array(Some(vec![bulk(next), RespValue::Array(Some(out))])))
}

// -- hyperloglog -----------------------------------------------------------
const HLL_M: usize = 16384;
const HLL_HDR_SIZE: usize = 16;
const HLL_DENSE_DATA: usize = 12288;
const HLL_DENSE_SIZE: usize = HLL_HDR_SIZE + HLL_DENSE_DATA;
const HLL_SPARSE_MAX_BYTES: usize = 3000;

fn hll_header(enc: u8, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    out[..4].copy_from_slice(b"HYLL");
    out[4] = enc;
    out[15] |= 0x80; // invalidate cached cardinality
    out
}
fn hll_dense_encode(regs: &[u8]) -> Vec<u8> {
    let mut out = hll_header(0, HLL_DENSE_SIZE);
    for (i, &r) in regs.iter().enumerate() {
        let v = (r & 0x3f) as u16;
        let bit = i * 6;
        let byte = bit / 8;
        let off = bit % 8;
        out[HLL_HDR_SIZE + byte] |= (v << off) as u8;
        if off > 2 && byte + 1 < HLL_DENSE_DATA {
            out[HLL_HDR_SIZE + byte + 1] |= (v >> (8 - off)) as u8;
        }
    }
    out
}
fn hll_sparse_encode(regs: &[u8]) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    let mut i = 0usize;
    while i < HLL_M {
        let v = regs[i];
        if v == 0 {
            let mut run = 1usize;
            while i + run < HLL_M && regs[i + run] == 0 { run += 1; }
            if run > 64 {
                let n = run - 1;
                data.push((((n >> 8) as u8) & 0x3f) | 0x40);
                data.push((n & 0xff) as u8);
            } else {
                data.push((run - 1) as u8);
            }
            i += run;
        } else {
            if v > 32 { return None; }
            let mut run = 1usize;
            while run < 4 && i + run < HLL_M && regs[i + run] == v { run += 1; }
            data.push((((v - 1) << 2) | ((run - 1) as u8)) | 0x80);
            i += run;
        }
    }
    if HLL_HDR_SIZE + data.len() > HLL_SPARSE_MAX_BYTES { return None; }
    let mut out = hll_header(1, HLL_HDR_SIZE + data.len());
    out[HLL_HDR_SIZE..].copy_from_slice(&data);
    Some(out)
}
fn hll_decode_sparse(data: &[u8]) -> Option<Vec<u8>> {
    let mut regs = vec![0u8; HLL_M];
    let mut idx = 0usize;
    let mut p = 0usize;
    while p < data.len() {
        let b = data[p];
        if b & 0xc0 == 0 {
            let run = (b & 0x3f) as usize + 1;
            p += 1;
            if idx + run > HLL_M { return None; }
            idx += run;
        } else if b & 0xc0 == 0x40 {
            if p + 1 >= data.len() { return None; }
            let run = ((((b & 0x3f) as usize) << 8) | data[p + 1] as usize) + 1;
            p += 2;
            if idx + run > HLL_M { return None; }
            idx += run;
        } else {
            let run = (b & 0x03) as usize + 1;
            let val = ((b >> 2) & 0x1f) + 1;
            p += 1;
            if idx + run > HLL_M { return None; }
            for j in 0..run { regs[idx + j] = val; }
            idx += run;
        }
    }
    if idx != HLL_M { return None; }
    Some(regs)
}
fn hll_decode(s: &[u8]) -> Result<(Vec<u8>, u8), &'static str> {
    let invalid = "WRONGTYPE Key is not a valid HyperLogLog string value.";
    if s.len() < HLL_HDR_SIZE || &s[..4] != b"HYLL" { return Err(invalid); }
    match s[4] {
        0 => {
            if s.len() != HLL_DENSE_SIZE { return Err(invalid); }
            let data = &s[HLL_HDR_SIZE..];
            let mut regs = vec![0u8; HLL_M];
            for (i, reg) in regs.iter_mut().enumerate() {
                let bit = i * 6;
                let byte = bit / 8;
                let off = bit % 8;
                let b0 = data[byte] as u16;
                let b1 = if byte + 1 < HLL_DENSE_DATA { data[byte + 1] as u16 } else { 0 };
                *reg = (((b0 >> off) | (b1 << (8 - off))) & 0x3f) as u8;
            }
            Ok((regs, 0))
        }
        1 => {
            match hll_decode_sparse(&s[HLL_HDR_SIZE..]) {
                Some(r) => Ok((r, 1)),
                None => Err("INVALIDOBJ Corrupted HLL object detected"),
            }
        }
        _ => Err(invalid),
    }
}
fn hll_encode(regs: &[u8], prefer_dense: bool) -> Vec<u8> {
    if !prefer_dense {
        if let Some(s) = hll_sparse_encode(regs) { return s; }
    }
    hll_dense_encode(regs)
}
type HllLoaded = (Vec<u8>, Option<i64>, u8);
fn load_hll(store: &mut dyn KvStore, key: &[u8]) -> SqlResult<Option<HllLoaded>> {
    match load(store, key)? {
        None => Ok(None),
        Some((KvValue::Str(s), exp)) => match hll_decode(&s) {
            Ok((r, enc)) => Ok(Some((r, exp, enc))),
            Err(msg) => Err(error(msg)),
        },
        Some((KvValue::Hll(r), exp)) if r.len() == HLL_M => Ok(Some((r, exp, 1))),
        Some(_) => Err(wrongtype()),
    }
}
fn hll_murmur64a(data: &[u8], seed: u64) -> u64 {
    const M: u64 = 0xc6a4a7935bd1e995;
    const R: u32 = 47;
    let mut h = seed ^ (data.len() as u64).wrapping_mul(M);
    let blocks = data.len() / 8;
    for i in 0..blocks {
        let mut k = u64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap());
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);
        h ^= k;
        h = h.wrapping_mul(M);
    }
    let tail = &data[blocks * 8..];
    if !tail.is_empty() {
        let mut k = 0u64;
        for (i, &b) in tail.iter().enumerate() { k |= (b as u64) << (8 * i); }
        h ^= k;
        h = h.wrapping_mul(M);
    }
    h ^= h >> R;
    h = h.wrapping_mul(M);
    h ^= h >> R;
    h
}
fn hll_hash(bytes: &[u8]) -> (usize, u8) {
    let h = hll_murmur64a(bytes, 0xadc83b19);
    let idx = (h & (HLL_M as u64 - 1)) as usize;
    let rest = (h >> 14) | (1u64 << 50);
    let rank = rest.trailing_zeros() as u8 + 1;
    (idx, rank)
}
fn hll_sigma(mut x: f64) -> f64 {
    if x == 1.0 { return f64::INFINITY; }
    let mut y = 1.0f64;
    let mut z = x;
    loop {
        x *= x;
        let zp = z;
        z += x * y;
        y += y;
        if zp == z { break; }
    }
    z
}
fn hll_tau(mut x: f64) -> f64 {
    if x == 0.0 || x == 1.0 { return 0.0; }
    let mut y = 1.0f64;
    let mut z = 1.0 - x;
    loop {
        x = x.sqrt();
        let zp = z;
        y *= 0.5;
        z -= (1.0 - x).powi(2) * y;
        if zp == z { break; }
    }
    z / 3.0
}
fn hll_estimate(regs: &[u8]) -> i64 {
    let m = HLL_M as f64;
    let mut hist = [0i64; 64];
    for &r in regs {
        let j = r as usize;
        if j < 64 { hist[j] += 1; }
    }
    let mut z = m * hll_tau((m - hist[51] as f64) / m);
    for j in (1..=50).rev() {
        z += hist[j] as f64;
        z *= 0.5;
    }
    z += m * hll_sigma(hist[0] as f64 / m);
    (0.721_347_520_444_481_7 * m * m / z).round() as i64
}
fn cmd_pfadd(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let loaded = load_hll(store, &args[0])?;
    let created = loaded.is_none();
    let (mut regs, exp, existing_enc) = match loaded {
        Some((r, e, enc)) => (r, e, Some(enc)),
        None => (vec![0u8; HLL_M], live_entry_exp(store, &args[0])?, None),
    };
    let mut changed = false;
    for v in &args[1..] {
        let (idx, rank) = hll_hash(v);
        if rank > regs[idx] { regs[idx] = rank; changed = true; }
    }
    if created || changed {
        let encoded = hll_encode(&regs, existing_enc == Some(0));
        save(store, &args[0], &KvValue::Str(encoded), exp)?;
    }
    Ok(RespValue::Integer(if created || changed { 1 } else { 0 }))
}
fn cmd_pfcount(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.is_empty() { return Err(error("ERR wrong number of arguments for 'pfcount' command")); }
    if args.len() == 1 {
        return match load(store, &args[0])? {
            None => Ok(RespValue::Integer(0)),
            Some((KvValue::Str(mut raw), exp)) => {
                let invalid_hdr = "WRONGTYPE Key is not a valid HyperLogLog string value.";
                if raw.len() < HLL_HDR_SIZE || &raw[..4] != b"HYLL" { return Err(error(invalid_hdr)); }
                let enc = raw[4];
                if enc > 1 || (enc == 0 && raw.len() != HLL_DENSE_SIZE) { return Err(error(invalid_hdr)); }
                if raw[15] & 0x80 == 0 {
                    let card = u64::from_le_bytes(raw[8..16].try_into().unwrap()) as i64;
                    return Ok(RespValue::Integer(card));
                }
                let (regs, _) = hll_decode(&raw).map_err(error)?;
                let card = hll_estimate(&regs);
                raw[8..16].copy_from_slice(&(card as u64).to_le_bytes());
                save(store, &args[0], &KvValue::Str(raw), exp)?;
                Ok(RespValue::Integer(card))
            }
            Some((KvValue::Hll(r), _)) if r.len() == HLL_M => Ok(RespValue::Integer(hll_estimate(&r))),
            Some(_) => Err(wrongtype()),
        };
    }
    let mut merged = vec![0u8; HLL_M];
    for k in args {
        if let Some((r, _, _)) = load_hll(store, k)? {
            for (a, b) in merged.iter_mut().zip(r) { if b > *a { *a = b; } }
        }
    }
    Ok(RespValue::Integer(hll_estimate(&merged)))
}
fn cmd_pfmerge(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let dest = &args[0];
    let mut merged = vec![0u8; HLL_M];
    let mut use_dense = false;
    for k in args {
        if let Some((r, _, enc)) = load_hll(store, k)? {
            if enc == 0 { use_dense = true; }
            for (a, b) in merged.iter_mut().zip(r) { if b > *a { *a = b; } }
        }
    }
    let dest_exp = match load(store, dest)? { Some((_, e)) => e, None => None };
    let encoded = hll_encode(&merged, use_dense);
    save(store, dest, &KvValue::Str(encoded), dest_exp)?;
    Ok(simple("OK"))
}
fn cmd_pfdebug(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() != 2 {
        return Err(error("ERR wrong number of arguments for 'pfdebug' command"));
    }
    let sub = upper(&args[0]);
    let key = &args[1];
    let Some((regs, exp, enc)) = load_hll(store, key)? else {
        return Err(error("ERR The specified key does not exist"));
    };
    match sub.as_str() {
        "GETREG" => {
            if enc == 1 {
                save(store, key, &KvValue::Str(hll_dense_encode(&regs)), exp)?;
            }
            Ok(RespValue::Array(Some(regs.into_iter().map(|r| RespValue::Integer(r as i64)).collect())))
        }
        "ENCODING" => Ok(RespValue::Simple(if enc == 0 { "dense" } else { "sparse" }.into())),
        "TODENSE" => {
            if enc == 0 { Ok(RespValue::Integer(0)) }
            else {
                save(store, key, &KvValue::Str(hll_dense_encode(&regs)), exp)?;
                Ok(RespValue::Integer(1))
            }
        }
        "DECODE" => Err(error("ERR HLL encoding is not sparse")),
        _ => Err(error(format!("ERR Unknown PFDEBUG subcommand '{}'", sub))),
    }
}

// -- geo -------------------------------------------------------------------
fn geo_encode(lon: f64, lat: f64) -> u64 {
    let minlon = -180.0f64;
    let maxlon = 180.0f64;
    let minlat = -85.05112878f64;
    let maxlat = 85.05112878f64;
    if !(minlon..=maxlon).contains(&lon) || !(minlat..=maxlat).contains(&lat) { return 0; }
    let lon_n = (((lon - minlon) / (maxlon - minlon)) * (1u64 << 26) as f64) as u64;
    let lat_n = (((lat - minlat) / (maxlat - minlat)) * (1u64 << 26) as f64) as u64;
    let mut v = 0u64;
    for i in 0..26 {
        v |= ((lat_n >> i) & 1) << (2 * i);
        v |= ((lon_n >> i) & 1) << (2 * i + 1);
    }
    v
}
fn geo_decode(score: f64) -> (f64, f64) {
    let v = score as u64;
    let mut lon_n = 0u64;
    let mut lat_n = 0u64;
    for i in 0..26 {
        lat_n |= ((v >> (2 * i)) & 1) << i;
        lon_n |= ((v >> (2 * i + 1)) & 1) << i;
    }
    let denom = (1u64 << 26) as f64;
    let lon_min = -180.0 + (lon_n as f64 * 1.0 / denom) * 360.0;
    let lon_max = -180.0 + ((lon_n as f64 + 1.0) * 1.0 / denom) * 360.0;
    let lat_min = -85.05112878 + (lat_n as f64 * 1.0 / denom) * 170.10225756;
    let lat_max = -85.05112878 + ((lat_n as f64 + 1.0) * 1.0 / denom) * 170.10225756;
    ((lon_min + lon_max) / 2.0, (lat_min + lat_max) / 2.0)
}
fn geo_dist(lon1: f64, lat1: f64, lon2: f64, lat2: f64) -> f64 {
    const R: f64 = 6372797.560856;
    let deg_rad = |d: f64| d * (std::f64::consts::PI / 180.0);
    let lon1r = deg_rad(lon1);
    let lon2r = deg_rad(lon2);
    let v = ((lon2r - lon1r) / 2.0).sin();
    if v == 0.0 { return R * (deg_rad(lat2) - deg_rad(lat1)).abs(); }
    let lat1r = deg_rad(lat1);
    let lat2r = deg_rad(lat2);
    let u = ((lat2r - lat1r) / 2.0).sin();
    let a = u * u + lat1r.cos() * lat2r.cos() * v * v;
    2.0 * R * a.sqrt().asin()
}
fn parse_geo_unit(b: &[u8]) -> SqlResult<f64> {
    match upper(b).as_str() {
        "M" => Ok(1.0),
        "KM" => Ok(1000.0),
        "MI" => Ok(1609.34),
        "FT" => Ok(0.3048),
        _ => Err(error("ERR unsupported unit provided. please use M, KM, FT, MI")),
    }
}
fn parse_geo_pair(lon: &[u8], lat: &[u8]) -> SqlResult<(f64, f64)> {
    let lon = parse_f64(lon)?;
    let lat = parse_f64(lat)?;
    if !(-180.0..=180.0).contains(&lon) || !(-85.05112878..=85.05112878).contains(&lat) {
        return Err(error(format!("ERR invalid longitude,latitude pair {:.6},{:.6}", lon, lat)));
    }
    Ok((lon, lat))
}
fn cmd_geoadd(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut nx, mut xx, mut ch) = (false, false, false);
    let mut i = 1usize;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "NX" => nx = true,
            "XX" => xx = true,
            "CH" => ch = true,
            _ => break,
        }
        i += 1;
    }
    if nx && xx { return Err(syntax()); }
    if args.len() <= i || !(args.len() - i).is_multiple_of(3) { return Err(syntax()); }
    let (mut z, exp) = match get_zset(store, &args[0])? {
        Some(x) => x,
        None => (Vec::new(), live_entry_exp(store, &args[0])?),
    };
    let mut added = 0i64;
    let mut changed = 0i64;
    while i < args.len() {
        let (lon, lat) = parse_geo_pair(&args[i], &args[i + 1])?;
        let member = args[i + 2].clone();
        let score = geo_encode(lon, lat) as f64;
        if let Some((_, s)) = z.iter_mut().find(|(m, _)| m == &member) {
            if nx { i += 3; continue; }
            if *s != score { *s = score; changed += 1; }
        } else {
            if xx { i += 3; continue; }
            z.push((member, score));
            added += 1;
            changed += 1;
        }
        i += 3;
    }
    zsort(&mut z);
    save(store, &args[0], &KvValue::ZSet(z), exp)?;
    Ok(RespValue::Integer(if ch { changed } else { added }))
}
fn cmd_geopos(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let out = args[1..].iter().map(|m| match zscore_val(&z, m) {
        Some(s) => {
            let (lon, lat) = geo_decode(s);
            RespValue::Array(Some(vec![RespValue::Double(lon), RespValue::Double(lat)]))
        }
        None => RespValue::Array(None),
    }).collect();
    Ok(RespValue::Array(Some(out)))
}
fn cmd_geodist(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let factor = args.get(3).map(|u| parse_geo_unit(u)).transpose()?.unwrap_or(1.0);
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let (Some(a), Some(b)) = (zscore_val(&z, &args[1]), zscore_val(&z, &args[2])) else {
        return Ok(RespValue::Bulk(None));
    };
    let (lon1, lat1) = geo_decode(a);
    let (lon2, lat2) = geo_decode(b);
    Ok(bulk(format!("{:.4}", geo_dist(lon1, lat1, lon2, lat2) / factor)))
}
fn cmd_geohash(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    const BASE32: &[u8] = b"0123456789bcdefghjkmnpqrstuvwxyz";
    let out = args[1..].iter().map(|m| match zscore_val(&z, m) {
        Some(s) => {
            let (lon, lat) = geo_decode(s);
            // Redis decodes the internal -85..85 latitude hash and re-encodes
            // with standard WGS84 -90..90 range, then emits 10 base32 chars
            // from the top 50 bits plus a zero padded final character.
            let step = 26u32;
            let lat_n = (((lat + 90.0) / 180.0) * (1u64 << step) as f64) as u64;
            let lon_n = (((lon + 180.0) / 360.0) * (1u64 << step) as f64) as u64;
            let mut bits = 0u64;
            for i in 0..26 {
                bits |= ((lat_n >> i) & 1) << (2 * i);
                bits |= ((lon_n >> i) & 1) << (2 * i + 1);
            }
            let mut hash = String::with_capacity(11);
            for i in 0..10usize {
                let shift = 52 - ((i + 1) * 5) as u32;
                let idx = ((bits >> shift) & 0x1f) as usize;
                hash.push(BASE32[idx] as char);
            }
            hash.push('0');
            bulk(hash)
        }
        None => RespValue::Bulk(None),
    }).collect();
    Ok(RespValue::Array(Some(out)))
}
struct GeoParams {
    shape: String,
    radius: f64,
    box_wh: (f64, f64),
    unit: f64,
    sort_desc: Option<bool>,
    count: Option<usize>,
    withdist: bool,
    withcoord: bool,
    withhash: bool,
    store_dist: bool,
}
fn geo_rows(z: &[(Vec<u8>, f64)], lon: f64, lat: f64, p: &GeoParams) -> Vec<(Vec<u8>, f64, f64)> {
    let mut rows = Vec::new();
    for (m, s) in z {
        let (mlon, mlat) = geo_decode(*s);
        let dist = geo_dist(lon, lat, mlon, mlat);
        let ok = if p.shape == "BYRADIUS" {
            dist <= p.radius
        } else {
            let dlat = ((mlat - lat).to_radians() * 6372797.560856).abs();
            let dlon = ((mlon - lon).to_radians() * 6372797.560856 * lat.to_radians().cos().abs().max(1e-12)).abs();
            dlon <= p.box_wh.0 && dlat <= p.box_wh.1
        };
        if ok { rows.push((m.clone(), *s, dist)); }
    }
    if let Some(desc) = p.sort_desc {
        rows.sort_by(|a, b| if desc { b.2.total_cmp(&a.2) } else { a.2.total_cmp(&b.2) });
    }
    if let Some(c) = p.count { rows.truncate(c); }
    rows
}
fn geo_reply(rows: Vec<(Vec<u8>, f64, f64)>, p: &GeoParams, storedist: bool) -> Vec<RespValue> {
    rows.into_iter().map(|(m, score, dist)| {
        if storedist {
            return bulk(fmt_f64(dist / p.unit));
        }
        if !p.withdist && !p.withcoord && !p.withhash { return bulk(m); }
        let mut v = vec![bulk(m)];
        if p.withdist { v.push(bulk(format!("{:.4}", dist / p.unit))); }
        if p.withhash { v.push(RespValue::Integer(score as i64)); }
        if p.withcoord {
            let (lo, la) = geo_decode(score);
            v.push(RespValue::Array(Some(vec![RespValue::Double(lo), RespValue::Double(la)])));
        }
        RespValue::Array(Some(v))
    }).collect()
}
fn parse_geo_radius(b: &[u8]) -> SqlResult<f64> {
    let s = std::str::from_utf8(b).map_err(|_| error("ERR need numeric radius"))?;
    let v = s.parse::<f64>().map_err(|_| error("ERR need numeric radius"))?;
    if v.is_nan() { return Err(error("ERR need numeric radius")); }
    Ok(v)
}
fn parse_geosearch_args(args: &[Vec<u8>], start: usize, store_mode: bool, z: &[(Vec<u8>, f64)]) -> SqlResult<(f64, f64, GeoParams)> {
    let mut from_member: Option<Vec<u8>> = None;
    let mut from_lonlat: Option<(f64, f64)> = None;
    let mut shape = String::new();
    let mut radius = 0.0f64;
    let mut box_wh = (0.0f64, 0.0f64);
    let mut unit = 1.0f64;
    let mut sort_desc = None;
    let mut count = None;
    let mut withdist = false;
    let mut withcoord = false;
    let mut withhash = false;
    let mut any_flag = false;
    let mut store_dist = false;
    let mut i = start;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "FROMMEMBER" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                from_member = Some(args[i + 1].clone());
                i += 2;
            }
            "FROMLONLAT" => {
                if i + 2 >= args.len() { return Err(syntax()); }
                from_lonlat = Some(parse_geo_pair(&args[i + 1], &args[i + 2])?);
                i += 3;
            }
            "BYRADIUS" => {
                if i + 2 >= args.len() { return Err(syntax()); }
                let raw_r = parse_geo_radius(&args[i + 1])?;
                if raw_r < 0.0 { return Err(error("ERR radius cannot be negative")); }
                shape = "BYRADIUS".into();
                unit = parse_geo_unit(&args[i + 2])?;
                radius = raw_r * unit;
                i += 3;
            }
            "BYBOX" => {
                if i + 3 >= args.len() { return Err(syntax()); }
                let w = parse_f64(&args[i + 1])?;
                let h = parse_f64(&args[i + 2])?;
                if w < 0.0 || h < 0.0 { return Err(error("ERR height or width cannot be negative")); }
                shape = "BYBOX".into();
                unit = parse_geo_unit(&args[i + 3])?;
                box_wh = (w * unit, h * unit);
                i += 4;
            }
            "ASC" => { sort_desc = Some(false); i += 1; }
            "DESC" => { sort_desc = Some(true); i += 1; }
            "COUNT" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let c = parse_i64(&args[i + 1])?;
                if c <= 0 { return Err(error("ERR COUNT must be > 0")); }
                count = Some(c as usize);
                i += 2;
                if i < args.len() && eqi(&args[i], "ANY") { any_flag = true; i += 1; }
            }
            "ANY" => { any_flag = true; i += 1; }
            "WITHCOORD" => { withcoord = true; i += 1; }
            "WITHDIST" => { withdist = true; i += 1; }
            "WITHHASH" => { withhash = true; i += 1; }
            "STOREDIST" if store_mode => { store_dist = true; i += 1; }
            "STORE" | "STOREDIST" if !store_mode => return Err(syntax()),
            _ => return Err(syntax()),
        }
    }
    if any_flag && count.is_none() { return Err(error("ERR the ANY argument requires COUNT argument")); }
    if shape.is_empty() { return Err(error("ERR exactly one of BYRADIUS and BYBOX can be specified")); }
    let (lon, lat) = if let Some((lo, la)) = from_lonlat {
        (lo, la)
    } else if let Some(m) = &from_member {
        let Some(s) = zscore_val(z, m) else { return Err(error("ERR could not decode requested zset member")); };
        geo_decode(s)
    } else {
        return Err(error("ERR exactly one of FROMMEMBER or FROMLONLAT can be specified"));
    };
    Ok((lon, lat, GeoParams { shape, radius, box_wh, unit, sort_desc, count, withdist, withcoord, withhash, store_dist }))
}
fn cmd_geosearch(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let (lon, lat, p) = parse_geosearch_args(args, 1, false, &z)?;
    let rows = geo_rows(&z, lon, lat, &p);
    Ok(RespValue::Array(Some(geo_reply(rows, &p, false))))
}
fn cmd_geosearchstore(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let src = &args[1];
    let z = get_zset(store, src)?.map(|(z, _)| z).unwrap_or_default();
    let (lon, lat, p) = parse_geosearch_args(args, 2, true, &z)?;
    let rows = geo_rows(&z, lon, lat, &p);
    let mut out: Vec<(Vec<u8>, f64)> = rows.into_iter().map(|(m, s, d)| (m, if p.store_dist { d / p.unit } else { s })).collect();
    zsort(&mut out);
    let n = out.len() as i64;
    if out.is_empty() { store.del_raw(&args[0])?; } else { save(store, &args[0], &KvValue::ZSet(out), None)?; }
    Ok(RespValue::Integer(n))
}
fn cmd_georadius(store: &mut dyn KvStore, name: &str, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if name.ends_with("_RO") && args.iter().any(|a| eqi(a, "STORE") || eqi(a, "STOREDIST")) {
        return Err(syntax());
    }
    let z = get_zset(store, &args[0])?.map(|(z, _)| z).unwrap_or_default();
    let (lon, lat, mut i) = if name.contains("BYMEMBER") {
        let Some(s) = zscore_val(&z, &args[1]) else { return Err(error("ERR could not decode requested zset member")); };
        let (lo, la) = geo_decode(s);
        (lo, la, 2usize)
    } else {
        if args.len() < 4 { return Err(syntax()); }
        let (lo, la) = parse_geo_pair(&args[1], &args[2])?;
        (lo, la, 3usize)
    };
    if i + 1 >= args.len() { return Err(syntax()); }
    let radius = parse_f64(&args[i])?;
    if radius < 0.0 { return Err(error("ERR radius cannot be negative")); }
    let unit = parse_geo_unit(&args[i + 1])?;
    i += 2;
    let mut p = GeoParams { shape: "BYRADIUS".into(), radius: radius * unit, box_wh: (0.0, 0.0), unit, sort_desc: None, count: None, withdist: false, withcoord: false, withhash: false, store_dist: false };
    let mut store_key: Option<Vec<u8>> = None;
    let mut storedist = false;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "WITHCOORD" => { p.withcoord = true; i += 1; }
            "WITHDIST" => { p.withdist = true; i += 1; }
            "WITHHASH" => { p.withhash = true; i += 1; }
            "ASC" => { p.sort_desc = Some(false); i += 1; }
            "DESC" => { p.sort_desc = Some(true); i += 1; }
            "COUNT" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                p.count = Some(parse_i64(&args[i + 1])?.max(1) as usize);
                i += 2;
            }
            "STORE" | "STOREDIST" => {
                if name.ends_with("_RO") { return Err(syntax()); }
                if i + 1 >= args.len() { return Err(syntax()); }
                storedist = eqi(&args[i], "STOREDIST");
                store_key = Some(args[i + 1].clone());
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    let rows = geo_rows(&z, lon, lat, &p);
    if let Some(dest) = store_key {
        let mut out: Vec<(Vec<u8>, f64)> = rows.into_iter().map(|(m, s, d)| (m, if storedist { d / unit } else { s })).collect();
        zsort(&mut out);
        let n = out.len() as i64;
        if out.is_empty() { store.del_raw(&dest)?; } else { save(store, &dest, &KvValue::ZSet(out), None)?; }
        return Ok(RespValue::Integer(n));
    }
    Ok(RespValue::Array(Some(geo_reply(rows, &p, false))))
}

// -- sort ------------------------------------------------------------------
pub(crate) fn cmd_sort(store: &mut dyn KvStore, args: &[Vec<u8>], read_only: bool) -> SqlResult<RespValue> {
    let mut desc = false;
    let mut alpha = false;
    let mut limit: Option<(usize, usize)> = None;
    let mut store_dest: Option<Vec<u8>> = None;
    let mut by: Option<Vec<u8>> = None;
    let mut gets: Vec<Vec<u8>> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "ALPHA" => { alpha = true; i += 1; }
            "ASC" => { desc = false; i += 1; }
            "DESC" => { desc = true; i += 1; }
            "BY" => { if i + 1 >= args.len() { return Err(syntax()); } by = Some(args[i + 1].clone()); i += 2; }
            "GET" => { if i + 1 >= args.len() { return Err(syntax()); } gets.push(args[i + 1].clone()); i += 2; }
            "LIMIT" => {
                if i + 2 >= args.len() { return Err(syntax()); }
                limit = Some(zlimit(args, i)?);
                i += 3;
            }
            "STORE" => {
                if read_only || i + 1 >= args.len() { return Err(syntax()); }
                store_dest = Some(args[i + 1].clone());
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    let mut vals: Vec<Vec<u8>> = match load(store, &args[0])? {
        None => Vec::new(),
        Some((KvValue::List(l), _)) => l,
        Some((KvValue::Set(s), _)) => s,
        Some((KvValue::ZSet(z), _)) => z.into_iter().map(|(m, _)| m).collect(),
        Some(_) => return Err(wrongtype()),
    };
    let subst = |pat: &[u8], elem: &[u8], store: &mut dyn KvStore| -> SqlResult<Option<Vec<u8>>> {
        if pat == b"#" { return Ok(Some(elem.to_vec())); }
        let mut out = Vec::with_capacity(pat.len() + elem.len());
        for &c in pat { if c == b'*' { out.extend_from_slice(elem); } else { out.push(c); } }
        if let Some(pos) = out.windows(2).position(|w| w == b"->") {
            let key = out[..pos].to_vec();
            let field = out[pos + 2..].to_vec();
            if let Some((h, _)) = load_hash(store, &key)? { return Ok(get_hash_field(&h, &field)); }
            return Ok(None);
        }
        Ok(get_string(store, &out)?.map(|(s, _)| s))
    };
    let sort_by = by.as_ref().filter(|p| !p.eq_ignore_ascii_case(b"nosort") && (p.contains(&b'*') || p.as_slice() == b"#"));
    if let Some(pat) = sort_by {
        let mut keyed = Vec::with_capacity(vals.len());
        for v in vals {
            let w = if pat.as_slice() == b"#" { Some(v.clone()) } else { subst(pat, &v, store)? };
            let num = if alpha { 0.0 } else {
                match &w {
                    None => 0.0,
                    Some(bytes) if bytes.is_empty() => 0.0,
                    Some(bytes) => std::str::from_utf8(bytes).ok().and_then(|s| s.parse::<f64>().ok())
                        .ok_or_else(|| error("ERR One or more scores can't be converted into double"))?,
                }
            };
            keyed.push((v, w.unwrap_or_default(), num));
        }
        keyed.sort_by(|a, b| {
            let ord = if alpha { a.1.cmp(&b.1) } else { a.2.total_cmp(&b.2) };
            ord.then_with(|| a.0.cmp(&b.0))
        });
        vals = keyed.into_iter().map(|(v, _, _)| v).collect();
    } else if by.is_none() {
        if !alpha {
            for v in &vals {
                if std::str::from_utf8(v).ok().and_then(|s| s.parse::<f64>().ok()).is_none() {
                    return Err(error("ERR One or more scores can't be converted into double"));
                }
            }
        }
        vals.sort_by(|a, b| {
            if alpha { a.cmp(b) } else {
                let an = std::str::from_utf8(a).ok().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                let bn = std::str::from_utf8(b).ok().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
                an.total_cmp(&bn).then_with(|| a.cmp(b))
            }
        });
    }
    if desc { vals.reverse(); }
    if let Some((off, cnt)) = limit { vals = vals.into_iter().skip(off).take(cnt).collect(); }
    let mut output: Vec<Option<Vec<u8>>> = Vec::new();
    if gets.is_empty() {
        for v in &vals { output.push(Some(v.clone())); }
    } else {
        for v in &vals {
            for pat in &gets {
                if pat.as_slice() == b"#" { output.push(Some(v.clone())); }
                else { output.push(subst(pat, v, store)?); }
            }
        }
    }
    if let Some(dest) = store_dest {
        let n = output.len() as i64;
        let list: Vec<Vec<u8>> = output.into_iter().map(|x| x.unwrap_or_default()).collect();
        if list.is_empty() { store.del_raw(&dest)?; } else { save(store, &dest, &KvValue::List(list), None)?; }
        Ok(RespValue::Integer(n))
    } else {
        Ok(RespValue::Array(Some(output.into_iter().map(|v| match v { Some(b) => bulk(b), None => RespValue::Null }).collect())))
    }
}

fn cmd_bzpop(store: &mut dyn KvStore, args: &[Vec<u8>], min: bool) -> SqlResult<RespValue> {
    if args.len() < 2 { return Err(syntax()); }
    let timeout = parse_f64(&args[args.len() - 1])?;
    if timeout < 0.0 { return Err(error("ERR timeout is negative")); }
    for key in &args[..args.len() - 1] {
        let Some((mut z, exp)) = get_zset(store, key)? else { continue; };
        if z.is_empty() { continue; }
        let idx = if min { 0 } else { z.len() - 1 };
        let (m, s) = z.remove(idx);
        save_nonempty(store, key, &KvValue::ZSet(z), exp, false)?;
        return Ok(RespValue::Array(Some(vec![
            bulk(key),
            bulk(m),
            RespValue::Double(s),
        ])));
    }
    Ok(RespValue::Array(None))
}
fn cmd_bzmpop(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 4 { return Err(syntax()); }
    let timeout = parse_f64(&args[0])?;
    if timeout < 0.0 { return Err(error("ERR timeout is negative")); }
    cmd_zmpop(store, &args[1..])
}

// -- streams ---------------------------------------------------------------
fn parse_stream_id_part(s: &[u8], default_seq: u64, allow_star: bool) -> SqlResult<(u64, u64, bool)> {
    let text = std::str::from_utf8(s).map_err(|_| error("ERR Invalid stream ID specified as stream command argument"))?;
    if text == "*" {
        if !allow_star { return Err(error("ERR Invalid stream ID specified as stream command argument")); }
        return Ok((0, 0, true));
    }
    if let Some((ms, rest)) = text.split_once('-') {
        let ms: u64 = ms.parse().map_err(|_| error("ERR Invalid stream ID specified as stream command argument"))?;
        if rest == "*" {
            if !allow_star { return Err(error("ERR Invalid stream ID specified as stream command argument")); }
            return Ok((ms, 0, true));
        }
        let seq: u64 = rest.parse().map_err(|_| error("ERR Invalid stream ID specified as stream command argument"))?;
        return Ok((ms, seq, false));
    }
    let ms: u64 = text.parse().map_err(|_| error("ERR Invalid stream ID specified as stream command argument"))?;
    Ok((ms, default_seq, false))
}
fn parse_xrange_id(s: &[u8], end: bool) -> SqlResult<((u64, u64), bool)> {
    let text = std::str::from_utf8(s).map_err(|_| error("ERR Invalid stream ID specified as stream command argument"))?;
    if text == "-" { return Ok(((0, 0), false)); }
    if text == "+" { return Ok(((u64::MAX, u64::MAX), false)); }
    let (excl, t) = if let Some(rest) = text.strip_prefix('(') { (true, rest) } else { (false, text) };
    let (ms, seq) = if let Some((a, b)) = t.split_once('-') {
        (a.parse::<u64>().map_err(|_| error("ERR Invalid stream ID specified as stream command argument"))?,
         b.parse::<u64>().map_err(|_| error("ERR Invalid stream ID specified as stream command argument"))?)
    } else {
        let ms: u64 = t.parse().map_err(|_| error("ERR Invalid stream ID specified as stream command argument"))?;
        (ms, if end { u64::MAX } else { 0 })
    };
    Ok(((ms, seq), excl))
}
fn stream_fields(args: &[Vec<u8>]) -> SqlResult<Vec<(Vec<u8>, Vec<u8>)>> {
    if args.is_empty() || !args.len().is_multiple_of(2) {
        return Err(error("ERR wrong number of arguments for 'xadd' command"));
    }
    Ok(args.as_chunks::<2>().0.iter().map(|p| (p[0].clone(), p[1].clone())).collect())
}
fn stream_entry_resp(e: &StreamEntry) -> RespValue {
    let mut f = Vec::with_capacity(e.fields.len() * 2);
    for (k, v) in &e.fields { f.push(bulk(k)); f.push(bulk(v)); }
    RespValue::Array(Some(vec![bulk(format!("{}-{}", e.id.0, e.id.1)), RespValue::Array(Some(f))]))
}
fn approx_maxlen(entries: &mut Vec<StreamEntry>, maxlen: usize, limit: Option<usize>) -> usize {
    let max_remove = limit.unwrap_or(100 * 100);
    let mut removed = 0usize;
    while entries.len() > removed {
        let chunk = (entries.len() - removed).min(100);
        if entries.len() - removed - chunk < maxlen { break; }
        if max_remove > 0 && removed + chunk > max_remove { break; }
        removed += chunk;
    }
    if removed > 0 {
        entries.drain(..removed);
    }
    removed
}
fn approx_minid(entries: &mut Vec<StreamEntry>, minid: (u64, u64), limit: Option<usize>) -> usize {
    let max_remove = limit.unwrap_or(100 * 100);
    let mut removed = 0usize;
    while entries.len() > removed {
        let chunk = (entries.len() - removed).min(100);
        let last_id = entries[removed + chunk - 1].id;
        if last_id >= minid { break; }
        if max_remove > 0 && removed + chunk > max_remove { break; }
        removed += chunk;
    }
    if removed > 0 { entries.drain(..removed); }
    removed
}
fn cmd_xadd(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let key = &args[0];
    let (mut nomkstream, mut maxlen, mut minid, mut approx_trim, mut trim_limit) = (false, None::<usize>, None::<(u64, u64)>, false, None::<usize>);
    let mut i = 1usize;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "NOMKSTREAM" => { nomkstream = true; i += 1; }
            "MAXLEN" | "MINID" => {
                let is_max = eqi(&args[i], "MAXLEN");
                i += 1;
                let mut approx = false;
                if i < args.len() && (args[i] == b"~" || args[i] == b"=") {
                    approx = args[i] == b"~";
                    i += 1;
                }
                approx_trim = approx;
                if i >= args.len() { return Err(syntax()); }
                if is_max {
                    maxlen = Some(parse_u64(&args[i])? as usize);
                } else {
                    let (a, b, _) = parse_stream_id_part(&args[i], 0, false)?;
                    minid = Some((a, b));
                }
                i += 1;
                if i < args.len() && eqi(&args[i], "LIMIT") {
                    if !approx { return Err(error("ERR syntax error, LIMIT cannot be used without the special ~ option")); }
                    if i + 1 >= args.len() { return Err(syntax()); }
                    trim_limit = Some(parse_u64(&args[i + 1])? as usize);
                    i += 2;
                }
            }
            "LIMIT" => return Err(error("ERR syntax error, LIMIT cannot be used without specifying a trimming strategy")),
            _ => break,
        }
    }
    if i >= args.len() { return Err(syntax()); }
    let id_arg = args[i].clone();
    i += 1;
    let fields = stream_fields(&args[i..])?;
    let (mut stream, exp) = match get_stream(store, key)? {
        Some(x) => x,
        None => {
            if nomkstream { return Ok(RespValue::Bulk(None)); }
            (StreamData { entries: Vec::new(), last_id: (0, 0), entries_added: 0, max_deleted_entry_id: (0, 0), groups: Vec::new() }, live_entry_exp(store, key)?)
        }
    };
    let now = now_ms().max(0) as u64;
    let (raw_ms, raw_seq, auto) = parse_stream_id_part(&id_arg, 0, true)?;
    let id = if auto && id_arg == b"*" {
        if now > stream.last_id.0 { (now, 0) } else { (stream.last_id.0, stream.last_id.1 + 1) }
    } else if auto {
        if raw_ms == 0 && raw_seq == 0 {
            if now > stream.last_id.0 { (now, 0) } else { (stream.last_id.0, stream.last_id.1 + 1) }
        } else if raw_ms == stream.last_id.0 {
            (raw_ms, stream.last_id.1 + 1)
        } else if raw_ms > stream.last_id.0 {
            (raw_ms, 0)
        } else {
            return Err(error("ERR The ID specified in XADD is equal or smaller than the target stream top item"));
        }
    } else {
        if (raw_ms, raw_seq) == (0, 0) {
            return Err(error("ERR The ID specified in XADD must be greater than 0-0"));
        }
        if (raw_ms, raw_seq) <= stream.last_id {
            return Err(error("ERR The ID specified in XADD is equal or smaller than the target stream top item"));
        }
        (raw_ms, raw_seq)
    };
    stream.entries.push(StreamEntry { id, fields });
    stream.last_id = id;
    stream.entries_added += 1;
    if approx_trim {
        if let Some(n) = maxlen { let _ = approx_maxlen(&mut stream.entries, n, trim_limit); }
        if let Some(mid) = minid { let _ = approx_minid(&mut stream.entries, mid, trim_limit); }
    } else {
        if let Some(n) = maxlen {
            if stream.entries.len() > n {
                let drop = stream.entries.len() - n;
                stream.entries.drain(..drop);
            }
        }
        if let Some(mid) = minid {
            stream.entries.retain(|e| e.id >= mid);
        }
    }
    save(store, key, &KvValue::Stream(stream), exp)?;
    Ok(bulk(format!("{}-{}", id.0, id.1)))
}
fn cmd_xlen(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    Ok(RespValue::Integer(get_stream(store, &args[0])?.map(|(s, _)| s.entries.len() as i64).unwrap_or(0)))
}
fn cmd_xrange(store: &mut dyn KvStore, args: &[Vec<u8>], rev: bool) -> SqlResult<RespValue> {
    let (start, end) = if rev {
        (parse_xrange_id(&args[2], false)?, parse_xrange_id(&args[1], true)?)
    } else {
        (parse_xrange_id(&args[1], false)?, parse_xrange_id(&args[2], true)?)
    };
    let mut count = usize::MAX;
    if args.len() >= 5 {
        if !eqi(&args[3], "COUNT") || args.len() != 5 { return Err(syntax()); }
        let n = parse_i64(&args[4])?;
        if n <= 0 { return Ok(RespValue::Array(None)); }
        count = n as usize;
    } else if args.len() != 3 { return Err(syntax()); }
    let Some((s, _)) = get_stream(store, &args[0])? else { return Ok(RespValue::Array(Some(vec![]))); };
    let mut entries: Vec<&StreamEntry> = s.entries.iter().filter(|e| {
        let after = if start.1 { e.id > start.0 } else { e.id >= start.0 };
        let before = if end.1 { e.id < end.0 } else { e.id <= end.0 };
        after && before
    }).collect();
    if rev { entries.reverse(); }
    Ok(RespValue::Array(Some(entries.into_iter().take(count).map(stream_entry_resp).collect())))
}
fn cmd_xdel(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let Some((mut s, exp)) = get_stream(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let mut ids = Vec::new();
    for a in &args[1..] { let (ms, seq, _) = parse_stream_id_part(a, 0, false)?; ids.push((ms, seq)); }
    let before = s.entries.len();
    for e in &s.entries {
        if ids.contains(&e.id) && e.id > s.max_deleted_entry_id { s.max_deleted_entry_id = e.id; }
    }
    s.entries.retain(|e| !ids.contains(&e.id));
    let n = (before - s.entries.len()) as i64;
    save(store, &args[0], &KvValue::Stream(s), exp)?;
    Ok(RespValue::Integer(n))
}
fn cmd_xtrim(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 3 { return Err(syntax()); }
    let mode = upper(&args[1]);
    let mut i = 2;
    let mut approx = false;
    if i < args.len() && (args[i] == b"~" || args[i] == b"=") {
        approx = args[i] == b"~";
        i += 1;
    }
    if i >= args.len() { return Err(syntax()); }
    let threshold = args[i].clone();
    i += 1;
    let mut trim_limit: Option<usize> = None;
    if i < args.len() {
        if eqi(&args[i], "LIMIT") {
            if !approx { return Err(error("ERR syntax error, LIMIT cannot be used without the special ~ option")); }
            if i + 1 >= args.len() { return Err(syntax()); }
            trim_limit = Some(parse_u64(&args[i + 1])? as usize);
            i += 2;
        } else {
            return Err(syntax());
        }
    }
    if i != args.len() { return Err(syntax()); }
    let Some((mut s, exp)) = get_stream(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let before = s.entries.len();
    match mode.as_str() {
        "MAXLEN" => {
            let n = parse_u64(&threshold)? as usize;
            if approx {
                let _ = approx_maxlen(&mut s.entries, n, trim_limit);
            } else if s.entries.len() > n {
                let drop = s.entries.len() - n;
                s.entries.drain(..drop);
            }
        }
        "MINID" => {
            let (ms, seq, _) = parse_stream_id_part(&threshold, 0, false)?;
            if approx {
                let _ = approx_minid(&mut s.entries, (ms, seq), trim_limit);
            } else {
                s.entries.retain(|e| e.id >= (ms, seq));
            }
        }
        _ => return Err(syntax()),
    }
    let n = (before - s.entries.len()) as i64;
    save(store, &args[0], &KvValue::Stream(s), exp)?;
    Ok(RespValue::Integer(n))
}
fn cmd_xsetid(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 2 { return Err(syntax()); }
    let (ms, seq, _) = parse_stream_id_part(&args[1], 0, false)?;
    let target = (ms, seq);
    let mut max_xdel: Option<(u64, u64)> = None;
    let mut new_entries_added: Option<u64> = None;
    let mut i = 2;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "ENTRIESADDED" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let raw = String::from_utf8_lossy(&args[i + 1]);
                let n: i64 = raw.parse().map_err(|_| error("ERR value is not an integer or out of range"))?;
                if n < 0 { return Err(error("ERR entries_added must be positive")); }
                new_entries_added = Some(n as u64);
                i += 2;
            }
            "MAXDELETEDID" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let (a, b, _) = parse_stream_id_part(&args[i + 1], 0, false)?;
                if target < (a, b) {
                    return Err(error("ERR The ID specified in XSETID is smaller than the provided max_deleted_entry_id"));
                }
                max_xdel = Some((a, b));
                i += 2;
            }
            _ => return Err(syntax()),
        }
    }
    let Some((mut s, exp)) = get_stream(store, &args[0])? else { return Err(error("ERR no such key")); };
    if target < s.max_deleted_entry_id {
        return Err(error("ERR The ID specified in XSETID is smaller than current max_deleted_entry_id"));
    }
    if let Some(top) = s.entries.last() {
        if target < top.id {
            return Err(error("ERR The ID specified in XSETID is smaller than the target stream top item"));
        }
        if let Some(n) = new_entries_added {
            if n < s.entries.len() as u64 {
                return Err(error("ERR The entries_added specified in XSETID is smaller than the target stream length"));
            }
        }
    } else if target < s.last_id {
        return Err(error("ERR The ID specified in XSETID is smaller than the target stream top item"));
    }
    s.last_id = target;
    if let Some(n) = new_entries_added { s.entries_added = n; }
    if let Some(m) = max_xdel { if m != (0, 0) { s.max_deleted_entry_id = m; } }
    save(store, &args[0], &KvValue::Stream(s), exp)?;
    Ok(simple("OK"))
}
fn cmd_xread(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut count, mut i) = (None::<usize>, 0usize);
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "COUNT" => { if i + 1 >= args.len() { return Err(syntax()); } let n = parse_i64(&args[i + 1])?; count = if n > 0 { Some(n as usize) } else { None }; i += 2; }
            "BLOCK" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let ms = parse_i64(&args[i + 1])?;
                if ms < 0 { return Err(error("ERR timeout is negative")); }
                i += 2;
            }
            "STREAMS" => { i += 1; break; }
            _ => return Err(syntax()),
        }
    }
    let rest = &args[i..];
    if rest.len() < 2 || !rest.len().is_multiple_of(2) { return Err(syntax()); }
    let n = rest.len() / 2;
    let (keys, ids) = rest.split_at(n);
    let mut out = Vec::new();
    for (k, idb) in keys.iter().zip(ids) {
        let Some((s, _)) = get_stream(store, k)? else { continue; };
        let start = if idb == b"$" { s.last_id } else { parse_xrange_id(idb, false)?.0 };
        let entries: Vec<RespValue> = s.entries.iter().filter(|e| e.id > start).take(count.unwrap_or(usize::MAX)).map(stream_entry_resp).collect();
        if !entries.is_empty() {
            out.push((bulk(k), RespValue::Array(Some(entries))));
        }
    }
    if out.is_empty() { Ok(RespValue::Array(None)) } else { Ok(RespValue::PairMap(out)) }
}
fn stream_consumer_mut<'a>(g: &'a mut StreamGroup, name: &[u8]) -> &'a mut StreamConsumer {
    if let Some(pos) = g.consumers.iter().position(|c| c.name == name) {
        &mut g.consumers[pos]
    } else {
        g.consumers.push(StreamConsumer { name: name.to_vec(), seen_time_ms: now_ms().max(0) as u64, active_time_ms: None });
        g.consumers.last_mut().unwrap()
    }
}
fn cmd_xgroup(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.is_empty() { return Err(syntax()); }
    let sub = upper(&args[0]);
    match sub.as_str() {
        "CREATE" => {
            if args.len() < 4 { return Err(syntax()); }
            let key = &args[1];
            let group = &args[2];
            let id_arg = &args[3];
            let (mut mkstream, mut entries_read) = (false, None);
            let mut i = 4;
            while i < args.len() {
                match upper(&args[i]).as_str() {
                    "MKSTREAM" => { mkstream = true; i += 1; }
                    "ENTRIESREAD" => {
                        if i + 1 >= args.len() { return Err(syntax()); }
                        let raw = String::from_utf8_lossy(&args[i + 1]);
                        let n: i64 = raw.parse().map_err(|_| error("ERR value is not an integer or out of range"))?;
                        if n < -1 { return Err(error("ERR value for ENTRIESREAD must be positive or -1")); }
                        entries_read = if n == -1 { None } else { Some(n as u64) };
                        i += 2;
                    }
                    _ => return Err(syntax()),
                }
            }
            let mut stream = match get_stream(store, key)? {
                Some((s, _)) => s,
                None => {
                    if !mkstream {
                        return Err(error("ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically."));
                    }
                    StreamData { entries: Vec::new(), last_id: (0, 0), entries_added: 0, max_deleted_entry_id: (0, 0), groups: Vec::new() }
                }
            };
            if stream.groups.iter().any(|g| g.name == *group) {
                return Err(error("BUSYGROUP Consumer Group name already exists"));
            }
            let last_id = if id_arg == b"$" { stream.last_id } else { let (a,b,_) = parse_stream_id_part(id_arg, 0, false)?; (a,b) };
            stream.groups.push(StreamGroup { name: group.clone(), last_id, entries_read, consumers: Vec::new(), pending: Vec::new() });
            let exp = live_entry_exp(store, key)?;
            save(store, key, &KvValue::Stream(stream), exp)?;
            Ok(simple("OK"))
        }
        "SETID" => {
            let err_setid = error("ERR unknown subcommand or wrong number of arguments for 'SETID'. Try XGROUP HELP.");
            if args.len() < 4 || args.len() == 5 || args.len() > 6 { return Err(err_setid); }
            let mut has_entriesread = false;
            let mut entries_read = None;
            if args.len() == 6 {
                if !eqi(&args[4], "ENTRIESREAD") { return Err(err_setid); }
                let raw = String::from_utf8_lossy(&args[5]);
                let n: i64 = raw.parse().map_err(|_| error("ERR value is not an integer or out of range"))?;
                if n < -1 { return Err(error("ERR value for ENTRIESREAD must be positive or -1")); }
                entries_read = if n == -1 { None } else { Some(n as u64) };
                has_entriesread = true;
            }
            let key_name = String::from_utf8_lossy(&args[1]).into_owned();
            let group_name = String::from_utf8_lossy(&args[2]).into_owned();
            let last_id = if args[3] == b"$" { None } else { let (a,b,_) = parse_stream_id_part(&args[3], 0, false)?; Some((a,b)) };
            let Some((mut s, exp)) = get_stream(store, &args[1])? else {
                return Err(error("ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically."));
            };
            let resolved_last = last_id.unwrap_or(s.last_id);
            let Some(g) = s.groups.iter_mut().find(|g| g.name == args[2]) else {
                return Err(error(format!("NOGROUP No such consumer group '{}' for key name '{}'", group_name, key_name)));
            };
            g.last_id = resolved_last;
            if has_entriesread { g.entries_read = entries_read; } else { g.entries_read = None; }
            save(store, &args[1], &KvValue::Stream(s), exp)?;
            Ok(simple("OK"))
        }
        "DESTROY" => {
            if args.len() != 3 { return Err(syntax()); }
            let Some((mut s, exp)) = get_stream(store, &args[1])? else {
                return Err(error("ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically."));
            };
            let before = s.groups.len();
            s.groups.retain(|g| g.name != args[2]);
            let n = (before - s.groups.len()) as i64;
            save(store, &args[1], &KvValue::Stream(s), exp)?;
            Ok(RespValue::Integer(n))
        }
        "CREATECONSUMER" => {
            if args.len() != 4 { return Err(syntax()); }
            let key_name = String::from_utf8_lossy(&args[1]).into_owned();
            let group_name = String::from_utf8_lossy(&args[2]).into_owned();
            let Some((mut s, exp)) = get_stream(store, &args[1])? else {
                return Err(error("ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically."));
            };
            let Some(g) = s.groups.iter_mut().find(|g| g.name == args[2]) else {
                return Err(error(format!("NOGROUP No such consumer group '{}' for key name '{}'", group_name, key_name)));
            };
            if g.consumers.iter().any(|c| c.name == args[3]) { return Ok(RespValue::Integer(0)); }
            g.consumers.push(StreamConsumer { name: args[3].clone(), seen_time_ms: now_ms().max(0) as u64, active_time_ms: None });
            save(store, &args[1], &KvValue::Stream(s), exp)?;
            Ok(RespValue::Integer(1))
        }
        "DELCONSUMER" => {
            if args.len() != 4 { return Err(syntax()); }
            let key_name = String::from_utf8_lossy(&args[1]).into_owned();
            let group_name = String::from_utf8_lossy(&args[2]).into_owned();
            let Some((mut s, exp)) = get_stream(store, &args[1])? else {
                return Err(error("ERR The XGROUP subcommand requires the key to exist. Note that for CREATE you may want to use the MKSTREAM option to create an empty stream automatically."));
            };
            let Some(g) = s.groups.iter_mut().find(|g| g.name == args[2]) else {
                return Err(error(format!("NOGROUP No such consumer group '{}' for key name '{}'", group_name, key_name)));
            };
            let Some(pos) = g.consumers.iter().position(|c| c.name == args[3]) else { return Ok(RespValue::Integer(0)); };
            g.consumers.remove(pos);
            let before = g.pending.len();
            g.pending.retain(|p| p.consumer != args[3]);
            let n = (before - g.pending.len()) as i64;
            save(store, &args[1], &KvValue::Stream(s), exp)?;
            Ok(RespValue::Integer(n))
        }
        "HELP" => Ok(RespValue::Array(Some(vec![RespValue::Simple("XGROUP <subcommand> [<arg> [value] [opt] ...]. Subcommands are:".into()),RespValue::Simple("CREATE <key> <groupname> <id|$> [option]".into()),RespValue::Simple("    Create a new consumer group. Options are:".into()),RespValue::Simple("    * MKSTREAM".into()),RespValue::Simple("      Create the empty stream if it does not exist.".into()),RespValue::Simple("    * ENTRIESREAD entries_read".into()),RespValue::Simple("      Set the group's entries_read counter (internal use).".into()),RespValue::Simple("CREATECONSUMER <key> <groupname> <consumer>".into()),RespValue::Simple("    Create a new consumer in the specified group.".into()),RespValue::Simple("DELCONSUMER <key> <groupname> <consumer>".into()),RespValue::Simple("    Remove the specified consumer.".into()),RespValue::Simple("DESTROY <key> <groupname>".into()),RespValue::Simple("    Remove the specified group.".into()),RespValue::Simple("SETID <key> <groupname> <id|$> [ENTRIESREAD entries_read]".into()),RespValue::Simple("    Set the current group ID and entries_read counter.".into()),RespValue::Simple("HELP".into()),RespValue::Simple("    Print this help.".into()),]))),
        _ => Err(error(format!("ERR Unknown subcommand '{}'", sub))),
    }
}
fn stream_range_has_tombstones_parts(len: usize, max_deleted: (u64, u64), start: Option<(u64, u64)>, end: Option<(u64, u64)>) -> bool {
    if len == 0 || max_deleted == (0, 0) { return false; }
    let start_id = start.unwrap_or((0, 0));
    let end_id = end.unwrap_or((u64::MAX, u64::MAX));
    start_id <= max_deleted && max_deleted <= end_id
}
fn stream_estimate_distance_parts(entries_added: u64, len: usize, last_id: (u64, u64), first_id: (u64, u64), max_deleted: (u64, u64), id: (u64, u64)) -> Option<u64> {
    if entries_added == 0 { return Some(0); }
    if len == 0 && id <= last_id { return Some(entries_added); }
    if id != (0, 0) && id < max_deleted { return None; }
    if id == last_id { return Some(entries_added); }
    if id > last_id { return None; }
    if max_deleted == (0, 0) || max_deleted < first_id {
        let base = entries_added.saturating_sub(len as u64);
        if id < first_id { return Some(base); }
        if id == first_id { return Some(base.saturating_add(1)); }
    }
    None
}
fn stream_group_lag_parts(entries_added: u64, len: usize, last_id: (u64, u64), first_id: (u64, u64), max_deleted: (u64, u64), g_last: (u64, u64), g_entries_read: Option<u64>) -> Option<i64> {
    if entries_added == 0 || len == 0 { return Some(0); }
    if g_last < first_id && max_deleted < first_id { return Some(len as i64); }
    if let Some(er) = g_entries_read {
        if !stream_range_has_tombstones_parts(len, max_deleted, Some(g_last), None) {
            return Some(entries_added as i64 - er as i64);
        }
    }
    if let Some(er) = stream_estimate_distance_parts(entries_added, len, last_id, first_id, max_deleted, g_last) {
        return Some(entries_added as i64 - er as i64);
    }
    None
}
fn cmd_xreadgroup(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let (mut group, mut consumer, mut count, mut noack, mut i) = (None, None, None, false, 0usize);
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "GROUP" => {
                if i + 2 >= args.len() { return Err(syntax()); }
                group = Some(args[i + 1].clone());
                consumer = Some(args[i + 2].clone());
                i += 3;
            }
            "COUNT" => { if i + 1 >= args.len() { return Err(syntax()); } let n = parse_i64(&args[i + 1])?; count = if n > 0 { Some(n as usize) } else { None }; i += 2; }
            "NOACK" => { noack = true; i += 1; }
            "BLOCK" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let ms = parse_i64(&args[i + 1])?;
                if ms < 0 { return Err(error("ERR timeout is negative")); }
                i += 2;
            }
            "STREAMS" => { i += 1; break; }
            _ => return Err(syntax()),
        }
    }
    let (Some(group), Some(consumer)) = (group, consumer) else { return Err(syntax()); };
    let rest = &args[i..];
    if rest.len() < 2 || !rest.len().is_multiple_of(2) { return Err(syntax()); }
    let n = rest.len() / 2;
    let keys = &rest[..n];
    let ids = &rest[n..];
    let mut out = Vec::new();
    for (k, idb) in keys.iter().zip(ids) {
        let Some((mut s, exp)) = get_stream(store, k)? else {
            return Err(error(format!(
                "NOGROUP No such key '{}' or consumer group '{}' in XREADGROUP with GROUP option",
                String::from_utf8_lossy(k), String::from_utf8_lossy(&group)
            )));
        };
        let Some(gi) = s.groups.iter().position(|g| g.name == group) else {
            return Err(error(format!(
                "NOGROUP No such key '{}' or consumer group '{}' in XREADGROUP with GROUP option",
                String::from_utf8_lossy(k), String::from_utf8_lossy(&group)
            )));
        };
        let last = s.groups[gi].last_id;
        let start = if idb == b">" { last } else { parse_xrange_id(idb, false)?.0 };
        let delivered: Vec<StreamEntry> = if idb == b">" {
            s.entries.iter().filter(|e| e.id > start).take(count.unwrap_or(usize::MAX)).cloned().collect()
        } else {
            let pending = &s.groups[gi].pending;
            s.entries.iter().filter(|e| e.id > start && pending.iter().any(|p| p.id == e.id && p.consumer == consumer))
                .take(count.unwrap_or(usize::MAX)).cloned().collect()
        };
        let now = now_ms().max(0) as u64;
        let entries_resp: Vec<RespValue> = delivered.iter().map(stream_entry_resp).collect();
        {
            let first_id = s.entries.first().map(|e| e.id).unwrap_or((0, 0));
            let live_len = s.entries.len();
            let entries_added = s.entries_added;
            let max_deleted = s.max_deleted_entry_id;
            let s_last_id = s.last_id;
            let g = &mut s.groups[gi];
            if idb == b">" && !delivered.is_empty() {
                for e in &delivered {
                    let next = if let Some(er) = g.entries_read {
                        if g.last_id >= first_id && !stream_range_has_tombstones_parts(live_len, max_deleted, Some(g.last_id), None) {
                            Some(er.saturating_add(1))
                        } else if entries_added > 0 {
                            stream_estimate_distance_parts(entries_added, live_len, s_last_id, first_id, max_deleted, e.id)
                        } else { None }
                    } else if entries_added > 0 {
                        stream_estimate_distance_parts(entries_added, live_len, s_last_id, first_id, max_deleted, e.id)
                    } else { None };
                    g.entries_read = next;
                    g.last_id = e.id;
                }
                if !noack {
                    for e in &delivered {
                        if let Some(p) = g.pending.iter_mut().find(|p| p.id == e.id) {
                            p.consumer = consumer.clone(); p.delivery_time_ms = now; p.delivery_count += 1;
                        } else {
                            g.pending.push(PendingEntry { id: e.id, consumer: consumer.clone(), delivery_time_ms: now, delivery_count: 1 });
                        }
                    }
                }
            } else if idb != b">" && !delivered.is_empty() {
                for e in &delivered {
                    if let Some(p) = g.pending.iter_mut().find(|p| p.id == e.id && p.consumer == consumer) {
                        p.delivery_time_ms = now;
                        p.delivery_count += 1;
                    }
                }
            }
            let c = stream_consumer_mut(g, &consumer);
            c.seen_time_ms = now;
            if idb == b">" && !delivered.is_empty() {
                c.active_time_ms = Some(now);
            }
        }
        save(store, k, &KvValue::Stream(s), exp)?;
        if idb != b">" || !delivered.is_empty() {
            out.push((bulk(k), RespValue::Array(Some(entries_resp))));
        }
    }
    if out.is_empty() { Ok(RespValue::Array(None)) } else { Ok(RespValue::PairMap(out)) }
}

fn cmd_xack(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 3 { return Err(syntax()); }
    let Some((mut s, exp)) = get_stream(store, &args[0])? else { return Ok(RespValue::Integer(0)); };
    let Some(g) = s.groups.iter_mut().find(|g| g.name == args[1]) else { return Ok(RespValue::Integer(0)); };
    let mut ids = Vec::new();
    for a in &args[2..] { let (ms, seq, _) = parse_stream_id_part(a, 0, false)?; ids.push((ms, seq)); }
    let before = g.pending.len();
    g.pending.retain(|p| !ids.contains(&p.id));
    let n = (before - g.pending.len()) as i64;
    save(store, &args[0], &KvValue::Stream(s), exp)?;
    Ok(RespValue::Integer(n))
}
fn cmd_xpending(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 2 { return Err(syntax()); }
    let key_name = String::from_utf8_lossy(&args[0]).into_owned();
    let group_name = String::from_utf8_lossy(&args[1]).into_owned();
    let Some((s, _)) = get_stream(store, &args[0])? else {
        return Err(error(format!("NOGROUP No such key '{}' or consumer group '{}'", key_name, group_name)));
    };
    let Some(g) = s.groups.iter().find(|g| g.name == args[1]) else {
        return Err(error(format!("NOGROUP No such key '{}' or consumer group '{}'", key_name, group_name)));
    };
    if args.len() == 2 {
        let mut min_id = (u64::MAX, u64::MAX);
        let mut max_id = (0u64, 0u64);
        let mut counts = Vec::<(Vec<u8>, usize)>::new();
        for p in &g.pending {
            if p.id < min_id { min_id = p.id; }
            if p.id > max_id { max_id = p.id; }
            if let Some((_, c)) = counts.iter_mut().find(|(n, _)| n == &p.consumer) { *c += 1; } else { counts.push((p.consumer.clone(), 1)); }
        }
        let consumers: Vec<RespValue> = counts.into_iter().map(|(n, c)| RespValue::Array(Some(vec![bulk(n), bulk(c.to_string())]))).collect();
        let consumers_resp = if g.pending.is_empty() { RespValue::Array(None) } else { RespValue::Array(Some(consumers)) };
        let min = if g.pending.is_empty() { RespValue::Bulk(None) } else { bulk(format!("{}-{}", min_id.0, min_id.1)) };
        let max = if g.pending.is_empty() { RespValue::Bulk(None) } else { bulk(format!("{}-{}", max_id.0, max_id.1)) };
        return Ok(RespValue::Array(Some(vec![RespValue::Integer(g.pending.len() as i64), min, max, consumers_resp])));
    }
    let mut i = 2usize;
    let mut min_idle = 0u64;
    if i < args.len() && eqi(&args[i], "IDLE") {
        if i + 1 >= args.len() { return Err(syntax()); }
        min_idle = parse_u64(&args[i + 1])?;
        i += 2;
    }
    if i + 2 >= args.len() { return Err(syntax()); }
    let start_id = if args[i] == b"-" { (0u64, 0u64) } else { parse_xrange_id(&args[i], false)?.0 };
    let end_id = if args[i + 1] == b"+" { (u64::MAX, u64::MAX) } else { parse_xrange_id(&args[i + 1], true)?.0 };
    let count = parse_i64(&args[i + 2])?;
    i += 3;
    let consumer_filter = if i < args.len() { Some(args[i].clone()) } else { None };
    if args.len() > i + 1 { return Err(syntax()); }
    if count <= 0 { return Ok(RespValue::Array(Some(vec![]))); }
    let count = count as usize;
    let now = now_ms().max(0) as u64;
    let mut out = Vec::new();
    for p in &g.pending {
        if p.id < start_id || p.id > end_id { continue; }
        if let Some(c) = &consumer_filter { if &p.consumer != c { continue; } }
        let idle_ms = now.saturating_sub(p.delivery_time_ms);
        if idle_ms < min_idle { continue; }
        if count > 0 && out.len() >= count { break; }
        out.push(RespValue::Array(Some(vec![
            bulk(format!("{}-{}", p.id.0, p.id.1)),
            bulk(&p.consumer),
            RespValue::Integer(idle_ms as i64),
            RespValue::Integer(p.delivery_count as i64),
        ])));
    }
    Ok(RespValue::Array(Some(out)))
}

fn cmd_xclaim(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 5 { return Err(syntax()); }
    let (key, group, consumer) = (&args[0], &args[1], &args[2]);
    let min_idle = parse_u64(&args[3])?;
    let mut ids = Vec::new();
    let mut i = 4;
    while i < args.len() && !matches!(upper(&args[i]).as_str(), "IDLE"|"TIME"|"RETRYCOUNT"|"FORCE"|"JUSTID"|"LASTID") {
        let (ms, seq, _) = parse_stream_id_part(&args[i], 0, false)?;
        ids.push((ms, seq));
        i += 1;
    }
    let (mut justid, mut retry, mut idle, mut time, mut force) = (false, None::<i64>, None::<i64>, None::<i64>, false);
    let mut lastid: Option<(u64,u64)> = None;
    while i < args.len() {
        let opt = upper(&args[i]);
        match opt.as_str() {
            "IDLE" | "TIME" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let v: i64 = String::from_utf8_lossy(&args[i + 1]).parse().map_err(|_| error(format!("ERR Invalid {} option argument for XCLAIM", opt)))?;
                if opt == "IDLE" { idle = Some(v); } else { time = Some(v); }
                i += 2;
            }
            "RETRYCOUNT" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let v: i64 = String::from_utf8_lossy(&args[i + 1]).parse().map_err(|_| error("ERR Invalid RETRYCOUNT option argument for XCLAIM"))?;
                if v < 0 { return Err(error("ERR Invalid RETRYCOUNT option argument for XCLAIM")); }
                retry = Some(v);
                i += 2;
            }
            "FORCE" => { force = true; i += 1; }
            "JUSTID" => { justid = true; i += 1; }
            "LASTID" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let (ms, seq, _) = parse_stream_id_part(&args[i + 1], 0, false)?;
                lastid = Some((ms, seq));
                i += 2;
            }
            _ => return Err(error(format!("ERR Unrecognized XCLAIM option '{}'", String::from_utf8_lossy(&args[i])))),
        }
    }
    let key_name = String::from_utf8_lossy(key).into_owned();
    let group_name = String::from_utf8_lossy(group).into_owned();
    let Some((mut s, exp)) = get_stream(store, key)? else {
        return Err(error(format!("NOGROUP No such key '{}' or consumer group '{}'", key_name, group_name)));
    };
    let Some(gi) = s.groups.iter().position(|g| g.name == *group) else {
        return Err(error(format!("NOGROUP No such key '{}' or consumer group '{}'", key_name, group_name)));
    };
    let now = now_ms().max(0) as u64;
    let delivery_time = if let Some(t) = time {
        if t < 0 || t > now as i64 { now } else { t as u64 }
    } else if let Some(idle_val) = idle {
        let t = (now as i64).saturating_sub(idle_val);
        if t < 0 || t > now as i64 { now } else { t as u64 }
    } else { now };
    let entries: Vec<StreamEntry> = s.entries.clone();
    let g = &mut s.groups[gi];
    if let Some(lid) = lastid { if lid > g.last_id { g.last_id = lid; } }
    let mut out = Vec::new();
    let mut claimed = false;
    for id in ids {
        let pos = g.pending.iter().position(|p| p.id == id);
        let Some(entry) = entries.iter().find(|e| e.id == id) else {
            if let Some(pos) = pos { g.pending.remove(pos); }
            continue;
        };
        if let Some(pos) = pos {
            if min_idle > 0 && now.saturating_sub(g.pending[pos].delivery_time_ms) < min_idle { continue; }
            let p = &mut g.pending[pos];
            p.consumer = consumer.clone();
            p.delivery_time_ms = delivery_time;
            if let Some(r) = retry { p.delivery_count = r as u64; }
            else if !justid { p.delivery_count += 1; }
        } else {
            if !force { continue; }
            let delivery_count = if justid { 1 } else { retry.unwrap_or(0) as u64 + 1 };
            g.pending.push(PendingEntry { id, consumer: consumer.clone(), delivery_time_ms: delivery_time, delivery_count });
        }
        let c = stream_consumer_mut(g, consumer);
        c.seen_time_ms = now;
        c.active_time_ms = Some(now);
        if justid { out.push(bulk(format!("{}-{}", id.0, id.1))); }
        else { out.push(stream_entry_resp(entry)); }
        claimed = true;
    }
    let c = stream_consumer_mut(g, consumer);
    c.seen_time_ms = now;
    if claimed { c.active_time_ms = Some(now); }
    save(store, key, &KvValue::Stream(s), exp)?;
    Ok(RespValue::Array(Some(out)))
}
fn cmd_xautoclaim(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    if args.len() < 5 { return Err(syntax()); }
    let (key, group, consumer) = (&args[0], &args[1], &args[2]);
    let min_idle = parse_u64(&args[3])?;
    let (start, _) = parse_xrange_id(&args[4], false)?;
    let mut count = 100usize;
    let mut justid = false;
    let mut i = 5;
    while i < args.len() {
        match upper(&args[i]).as_str() {
            "COUNT" => {
                if i + 1 >= args.len() { return Err(syntax()); }
                let n = parse_i64(&args[i + 1])?;
                if n <= 0 { return Err(error("ERR COUNT must be > 0")); }
                count = n as usize;
                i += 2;
            }
            "JUSTID" => { justid = true; i += 1; }
            _ => return Err(syntax()),
        }
    }
    let key_name = String::from_utf8_lossy(key).into_owned();
    let group_name = String::from_utf8_lossy(group).into_owned();
    let Some((mut s, exp)) = get_stream(store, key)? else {
        return Err(error(format!("NOGROUP No such key '{}' or consumer group '{}'", key_name, group_name)));
    };
    let Some(gi) = s.groups.iter().position(|g| g.name == *group) else {
        return Err(error(format!("NOGROUP No such key '{}' or consumer group '{}'", key_name, group_name)));
    };
    let now = now_ms().max(0) as u64;
    let entries = s.entries.clone();
    let g = &mut s.groups[gi];
    let mut old = std::mem::take(&mut g.pending);
    old.sort_by_key(|p| p.id);
    let mut keep = Vec::new();
    let mut claimed = Vec::new();
    let mut deleted = Vec::new();
    let mut next = (0u64, 0u64);
    let mut remaining = count;
    let mut attempts = count.saturating_mul(10);
    let mut idx = 0usize;
    while idx < old.len() {
        let p = &old[idx];
        if p.id < start { keep.push(p.clone()); idx += 1; continue; }
        if remaining == 0 || attempts == 0 {
            next = p.id;
            keep.extend(old[idx..].iter().cloned());
            break;
        }
        attempts -= 1;
        let Some(entry) = entries.iter().find(|e| e.id == p.id) else {
            deleted.push(bulk(format!("{}-{}", p.id.0, p.id.1)));
            remaining -= 1;
            idx += 1;
            continue;
        };
        if min_idle > 0 && now.saturating_sub(p.delivery_time_ms) < min_idle {
            keep.push(p.clone()); idx += 1; continue;
        }
        let mut np = p.clone();
        np.consumer = consumer.clone();
        np.delivery_time_ms = now;
        if !justid { np.delivery_count += 1; }
        if justid { claimed.push(bulk(format!("{}-{}", p.id.0, p.id.1))); }
        else { claimed.push(stream_entry_resp(entry)); }
        keep.push(np);
        remaining -= 1;
        idx += 1;
    }
    g.pending = keep;
    let c = stream_consumer_mut(g, consumer);
    c.seen_time_ms = now;
    if !claimed.is_empty() { c.active_time_ms = Some(now); }
    save(store, key, &KvValue::Stream(s), exp)?;
    Ok(RespValue::Array(Some(vec![
        bulk(format!("{}-{}", next.0, next.1)),
        RespValue::Array(Some(claimed)),
        RespValue::Array(Some(deleted)),
    ])))
}
fn cmd_xinfo(store: &mut dyn KvStore, args: &[Vec<u8>]) -> SqlResult<RespValue> {
    let sub = upper(args.first().map(|a| a.as_slice()).unwrap_or(b""));
    if sub == "HELP" {
        return Ok(RespValue::Array(Some(vec![RespValue::Simple("XINFO <subcommand> [<arg> [value] [opt] ...]. Subcommands are:".into()),RespValue::Simple("CONSUMERS <key> <groupname>".into()),RespValue::Simple("    Show consumers of <groupname>.".into()),RespValue::Simple("GROUPS <key>".into()),RespValue::Simple("    Show the stream consumer groups.".into()),RespValue::Simple("STREAM <key> [FULL [COUNT <count>]".into()),RespValue::Simple("    Show information about the stream.".into()),RespValue::Simple("HELP".into()),RespValue::Simple("    Print this help.".into()),])));
    }
    if args.len() < 2 { return Err(syntax()); }
    let Some((s, _)) = get_stream(store, &args[1])? else { return Err(error("ERR no such key")); };
    match sub.as_str() {
        "STREAM" => {
            if args.len() > 2 && !eqi(&args[2], "FULL") {
                return Err(error("ERR unknown subcommand or wrong number of arguments for 'STREAM'. Try XINFO HELP."));
            }
            let mut full = false;
            let mut count_limit: Option<usize> = None;
            let mut ai = 2usize;
            while ai < args.len() {
                if eqi(&args[ai], "FULL") {
                    full = true;
                    ai += 1;
                    if ai < args.len() && eqi(&args[ai], "COUNT") {
                        if ai + 1 >= args.len() { return Err(syntax()); }
                        count_limit = Some(parse_i64(&args[ai + 1])?.max(1) as usize);
                        ai += 2;
                    }
                } else { return Err(syntax()); }
            }
            if !full {
                if args.len() > 2 { return Err(error("ERR unknown subcommand or wrong number of arguments for 'STREAM'. Try XINFO HELP.")); }
                let rkeys = if s.entries.is_empty() { 0 } else { s.entries.len().div_ceil(100) };
                let rnodes = if s.entries.is_empty() { 1 } else { rkeys + 1 };
                return Ok(RespValue::Map(vec![
                    (bulk("length"), RespValue::Integer(s.entries.len() as i64)),
                    (bulk("radix-tree-keys"), RespValue::Integer(rkeys as i64)),
                    (bulk("radix-tree-nodes"), RespValue::Integer(rnodes as i64)),
                    (bulk("last-generated-id"), bulk(format!("{}-{}", s.last_id.0, s.last_id.1))),
                    (bulk("max-deleted-entry-id"), bulk(format!("{}-{}", s.max_deleted_entry_id.0, s.max_deleted_entry_id.1))),
                    (bulk("entries-added"), RespValue::Integer(s.entries_added as i64)),
                    (bulk("recorded-first-entry-id"), bulk(s.entries.first().map(|e| format!("{}-{}", e.id.0, e.id.1)).unwrap_or_else(|| "0-0".into()))),
                    (bulk("groups"), RespValue::Integer(s.groups.len() as i64)),
                    (bulk("first-entry"), s.entries.first().map(stream_entry_resp).unwrap_or(RespValue::Null)),
                    (bulk("last-entry"), s.entries.last().map(stream_entry_resp).unwrap_or(RespValue::Null)),
                ]));
            }
            let entries: Vec<RespValue> = s.entries.iter().take(count_limit.unwrap_or(usize::MAX)).map(stream_entry_resp).collect();
            let first_id = s.entries.first().map(|e| e.id).unwrap_or((0, 0));
            let groups: Vec<RespValue> = s.groups.iter().map(|g| {
                let entries_read = match g.entries_read { Some(n) => RespValue::Integer(n as i64), None => RespValue::Null };
                let lag = match stream_group_lag_parts(s.entries_added, s.entries.len(), s.last_id, first_id, s.max_deleted_entry_id, g.last_id, g.entries_read) {
                    Some(v) => RespValue::Integer(v), None => RespValue::Null,
                };
                let pending: Vec<RespValue> = g.pending.iter().map(|p| RespValue::Array(Some(vec![
                    bulk(format!("{}-{}", p.id.0, p.id.1)),
                    bulk(&p.consumer),
                    RespValue::Integer(p.delivery_time_ms as i64),
                    RespValue::Integer(p.delivery_count as i64),
                ]))).collect();
                let consumers: Vec<RespValue> = g.consumers.iter().map(|c| {
                    let cp: Vec<RespValue> = g.pending.iter().filter(|p| p.consumer == c.name).map(|p| RespValue::Array(Some(vec![
                        bulk(format!("{}-{}", p.id.0, p.id.1)),
                        RespValue::Integer(p.delivery_time_ms as i64),
                        RespValue::Integer(p.delivery_count as i64),
                    ]))).collect();
                    RespValue::Map(vec![
                        (bulk("name"), bulk(&c.name)),
                        (bulk("seen-time"), RespValue::Integer(c.seen_time_ms as i64)),
                        (bulk("active-time"), RespValue::Integer(c.active_time_ms.map(|t| t as i64).unwrap_or(-1))),
                        (bulk("pel-count"), RespValue::Integer(cp.len() as i64)),
                        (bulk("pending"), RespValue::Array(Some(cp))),
                    ])
                }).collect();
                RespValue::Map(vec![
                    (bulk("name"), bulk(&g.name)),
                    (bulk("last-delivered-id"), bulk(format!("{}-{}", g.last_id.0, g.last_id.1))),
                    (bulk("entries-read"), entries_read),
                    (bulk("lag"), lag),
                    (bulk("pel-count"), RespValue::Integer(g.pending.len() as i64)),
                    (bulk("pending"), RespValue::Array(Some(pending))),
                    (bulk("consumers"), RespValue::Array(Some(consumers))),
                ])
            }).collect();
            Ok(RespValue::Map(vec![
                (bulk("length"), RespValue::Integer(s.entries.len() as i64)),
                (bulk("radix-tree-keys"), RespValue::Integer(if s.entries.is_empty() { 0 } else { 1 })),
                (bulk("radix-tree-nodes"), RespValue::Integer(if s.entries.is_empty() { 1 } else { 2 })),
                (bulk("last-generated-id"), bulk(format!("{}-{}", s.last_id.0, s.last_id.1))),
                (bulk("max-deleted-entry-id"), bulk(format!("{}-{}", s.max_deleted_entry_id.0, s.max_deleted_entry_id.1))),
                (bulk("entries-added"), RespValue::Integer(s.entries_added as i64)),
                (bulk("recorded-first-entry-id"), bulk(s.entries.first().map(|e| format!("{}-{}", e.id.0, e.id.1)).unwrap_or_else(|| "0-0".into()))),
                (bulk("entries"), RespValue::Array(Some(entries))),
                (bulk("groups"), RespValue::Array(Some(groups))),
            ]))
        }
        "GROUPS" => {
            let now = now_ms().max(0) as u64;
            let _ = now;
            let first_id = s.entries.first().map(|e| e.id).unwrap_or((0, 0));
            let out: Vec<RespValue> = s.groups.iter().map(|g| {
                let lag = match stream_group_lag_parts(s.entries_added, s.entries.len(), s.last_id, first_id, s.max_deleted_entry_id, g.last_id, g.entries_read) {
                    Some(v) => RespValue::Integer(v), None => RespValue::Null,
                };
                let entries_read = match g.entries_read {
                    Some(n) => RespValue::Integer(n as i64),
                    None => RespValue::Null,
                };
                RespValue::Map(vec![
                    (bulk("name"), bulk(&g.name)),
                    (bulk("consumers"), RespValue::Integer(g.consumers.len() as i64)),
                    (bulk("pending"), RespValue::Integer(g.pending.len() as i64)),
                    (bulk("last-delivered-id"), bulk(format!("{}-{}", g.last_id.0, g.last_id.1))),
                    (bulk("entries-read"), entries_read),
                    (bulk("lag"), lag),
                ])
            }).collect();
            Ok(RespValue::Array(Some(out)))
        }
        "CONSUMERS" => {
            if args.len() < 3 { return Err(syntax()); }
            let Some(g) = s.groups.iter().find(|g| g.name == args[2]) else {
                return Err(error(format!(
                    "NOGROUP No such consumer group '{}' for key name '{}'",
                    String::from_utf8_lossy(&args[2]), String::from_utf8_lossy(&args[1])
                )));
            };
            let now = now_ms();
            let out: Vec<RespValue> = g.consumers.iter().map(|c| {
                let idle = now.saturating_sub(c.seen_time_ms as i64).max(0);
                let inactive = c.active_time_ms
                    .map(|t| now.saturating_sub(t as i64).max(0))
                    .unwrap_or(-1);
                RespValue::Map(vec![
                    (bulk("name"), bulk(&c.name)),
                    (bulk("pending"), RespValue::Integer(g.pending.iter().filter(|p| p.consumer == c.name).count() as i64)),
                    (bulk("idle"), RespValue::Integer(idle)),
                    (bulk("inactive"), RespValue::Integer(inactive)),
                ])
            }).collect();
            Ok(RespValue::Array(Some(out)))
        }
        "HELP" => Ok(RespValue::Array(Some(vec![RespValue::Simple("XINFO <subcommand> [<arg> [value] [opt] ...]. Subcommands are:".into()),RespValue::Simple("CONSUMERS <key> <groupname>".into()),RespValue::Simple("    Show consumers of <groupname>.".into()),RespValue::Simple("GROUPS <key>".into()),RespValue::Simple("    Show the stream consumer groups.".into()),RespValue::Simple("STREAM <key> [FULL [COUNT <count>]".into()),RespValue::Simple("    Show information about the stream.".into()),RespValue::Simple("HELP".into()),RespValue::Simple("    Print this help.".into()),]))),
        _ => Err(error(format!("ERR Unknown subcommand '{}'", sub))),
    }
}
