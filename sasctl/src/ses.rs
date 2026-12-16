use anyhow::{Result, bail};
use serde::Serialize;

use crate::output::{Render, Table};

pub const PAGE_CONFIGURATION: u8 = 0x01;
pub const PAGE_STATUS: u8 = 0x02;
pub const PAGE_ELEMENT_DESCRIPTOR: u8 = 0x07;
pub const ELEMENT_COOLING: u8 = 0x03;
pub const ALLOC_LEN: usize = 4096;
const ATTEMPTS: usize = 3;

pub type ReadFn<'a> = dyn Fn(&[u8], usize) -> Result<Vec<u8>> + 'a;

pub fn receive_diagnostic_cdb(page: u8) -> [u8; 6] {
    let [hi, lo] = (ALLOC_LEN as u16).to_be_bytes();
    [0x1c, 0x01, page, hi, lo, 0]
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([
        b.get(at).copied().unwrap_or(0),
        b.get(at + 1).copied().unwrap_or(0),
    ])
}

fn be32(b: &[u8], at: usize) -> u32 {
    let mut out = [0u8; 4];
    if let Some(src) = b.get(at..at + 4) {
        out.copy_from_slice(src);
    }
    u32::from_be_bytes(out)
}

fn page_end(b: &[u8]) -> usize {
    (4 + be16(b, 2) as usize).min(b.len())
}

fn check_page(b: &[u8], page: u8) -> Result<()> {
    if b.len() < 8 {
        bail!("SES page {page:#04x} is {} bytes, too short", b.len());
    }
    if b[0] != page {
        bail!("asked for SES page {page:#04x}, got {:#04x}", b[0]);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeHeader {
    pub element_type: u8,
    pub count: u8,
    pub subenclosure: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configuration {
    pub generation: u32,
    pub types: Vec<TypeHeader>,
}

pub fn parse_configuration(b: &[u8]) -> Result<Configuration> {
    check_page(b, PAGE_CONFIGURATION)?;
    let end = page_end(b);
    let mut at = 8;
    let mut type_count = 0usize;
    for _ in 0..=b[1] {
        if at + 4 > end {
            bail!("SES configuration page ends inside an enclosure descriptor");
        }
        type_count += b[at + 2] as usize;
        at += b[at + 3] as usize + 4;
    }
    let mut types = Vec::with_capacity(type_count);
    for _ in 0..type_count {
        if at + 4 > end {
            bail!("SES configuration page ends inside the type descriptor headers");
        }
        types.push(TypeHeader {
            element_type: b[at],
            count: b[at + 1],
            subenclosure: b[at + 2],
        });
        at += 4;
    }
    Ok(Configuration {
        generation: be32(b, 4),
        types,
    })
}

pub fn status_name(code: u8) -> &'static str {
    match code {
        0x0 => "unsupported",
        0x1 => "ok",
        0x2 => "critical",
        0x3 => "noncritical",
        0x4 => "unrecoverable",
        0x5 => "not installed",
        0x6 => "unknown",
        0x7 => "not available",
        0x8 => "no access allowed",
        _ => "reserved",
    }
}

pub fn speed_name(code: u8) -> &'static str {
    match code {
        0 => "stopped",
        1 => "lowest",
        2 => "second lowest",
        3 => "third lowest",
        4 => "intermediate",
        5 => "third highest",
        6 => "second highest",
        _ => "highest",
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Fan {
    pub index: usize,
    pub subenclosure: u8,
    pub description: Option<String>,
    pub status: &'static str,
    pub failed: bool,
    pub off: bool,
    pub rpm: Option<u32>,
    pub speed: &'static str,
}

fn cooling_element(index: usize, subenclosure: u8, e: &[u8]) -> Fan {
    let code = e[0] & 0x0f;
    let raw = (u32::from(e[1] & 0x07) << 8) | u32::from(e[2]);
    Fan {
        index,
        subenclosure,
        description: None,
        status: status_name(code),
        failed: e[1] & 0x40 != 0,
        off: e[1] & 0x10 != 0,
        rpm: (code != 0x0 && code != 0x5).then_some(raw * 10),
        speed: speed_name(e[3] & 0x07),
    }
}

pub fn parse_fans(config: &Configuration, b: &[u8]) -> Result<Vec<Fan>> {
    check_page(b, PAGE_STATUS)?;
    let end = page_end(b);
    let mut fans = Vec::new();
    let mut at = 8;
    for ty in &config.types {
        at += 4;
        for _ in 0..ty.count {
            if at + 4 > end {
                bail!("SES status page ends before the elements the configuration lists");
            }
            if ty.element_type == ELEMENT_COOLING {
                fans.push(cooling_element(fans.len(), ty.subenclosure, &b[at..at + 4]));
            }
            at += 4;
        }
    }
    Ok(fans)
}

pub fn parse_cooling_descriptors(config: &Configuration, b: &[u8]) -> Result<Vec<String>> {
    check_page(b, PAGE_ELEMENT_DESCRIPTOR)?;
    let end = page_end(b);
    let mut at = 8;
    let mut next = || -> Result<String> {
        if at + 4 > end {
            bail!("SES element descriptor page ends early");
        }
        let len = be16(b, at + 2) as usize;
        let text = b.get(at + 4..(at + 4 + len).min(end)).unwrap_or(&[]);
        at += 4 + len;
        Ok(String::from_utf8_lossy(text)
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_string())
    };
    let mut names = Vec::new();
    for ty in &config.types {
        next()?;
        for _ in 0..ty.count {
            let text = next()?;
            if ty.element_type == ELEMENT_COOLING {
                names.push(text);
            }
        }
    }
    Ok(names)
}

pub fn read_fans(read: &ReadFn) -> Result<Vec<Fan>> {
    for _ in 0..ATTEMPTS {
        let config = parse_configuration(&read(
            &receive_diagnostic_cdb(PAGE_CONFIGURATION),
            ALLOC_LEN,
        )?)?;
        let status = read(&receive_diagnostic_cdb(PAGE_STATUS), ALLOC_LEN)?;
        if be32(&status, 4) != config.generation {
            continue;
        }
        let mut fans = parse_fans(&config, &status)?;
        let names = read(&receive_diagnostic_cdb(PAGE_ELEMENT_DESCRIPTOR), ALLOC_LEN)
            .ok()
            .filter(|d| be32(d, 4) == config.generation)
            .and_then(|d| parse_cooling_descriptors(&config, &d).ok());
        if let Some(names) = names {
            for (fan, name) in fans.iter_mut().zip(names) {
                fan.description = (!name.is_empty()).then_some(name);
            }
        }
        return Ok(fans);
    }
    bail!("the enclosure configuration changed while it was being read, try again")
}

#[derive(Clone, Debug, Serialize)]
pub struct EnclosureFans {
    pub enclosure: u16,
    pub fans: Vec<Fan>,
    pub error: Option<String>,
}

impl EnclosureFans {
    pub fn read(enclosure: u16, read: &ReadFn) -> Self {
        match read_fans(read) {
            Ok(fans) => Self {
                enclosure,
                fans,
                error: None,
            },
            Err(e) => Self {
                enclosure,
                fans: Vec::new(),
                error: Some(format!("{e:#}")),
            },
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FanList {
    pub enclosures: Vec<EnclosureFans>,
}

impl Render for FanList {
    fn render(&self, out: &mut String) {
        let mut t = Table::new(["Enclosure", "Fan", "Description", "Status", "RPM", "Speed"]);
        for e in &self.enclosures {
            for f in &e.fans {
                t.row([
                    e.enclosure.to_string(),
                    f.index.to_string(),
                    f.description.clone().unwrap_or_else(|| "-".into()),
                    f.status.to_string(),
                    f.rpm.map_or_else(|| "-".into(), |r| r.to_string()),
                    f.speed.to_string(),
                ]);
            }
        }
        if t.is_empty() {
            out.push_str("No enclosure fans found\n");
        } else {
            t.render(out);
        }
        for e in self.enclosures.iter().filter(|e| e.error.is_some()) {
            out.push_str(&format!(
                "enclosure {}: {}\n",
                e.enclosure,
                e.error.as_deref().unwrap_or_default()
            ));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn config_page(generation: u32, types: &[(u8, u8)]) -> Vec<u8> {
        let mut b = vec![PAGE_CONFIGURATION, 0, 0, 0];
        b.extend_from_slice(&generation.to_be_bytes());
        b.extend_from_slice(&[0x11, 0, types.len() as u8, 36]);
        b.extend_from_slice(&[0u8; 36]);
        for (ty, count) in types {
            b.extend_from_slice(&[*ty, *count, 0, 0]);
        }
        let len = (b.len() - 4) as u16;
        b[2..4].copy_from_slice(&len.to_be_bytes());
        b
    }

    pub(crate) fn status_page(generation: u32, elements: &[[u8; 4]]) -> Vec<u8> {
        let mut b = vec![PAGE_STATUS, 0, 0, 0];
        b.extend_from_slice(&generation.to_be_bytes());
        for e in elements {
            b.extend_from_slice(e);
        }
        let len = (b.len() - 4) as u16;
        b[2..4].copy_from_slice(&len.to_be_bytes());
        b
    }

    pub(crate) fn descriptor_page(generation: u32, texts: &[&str]) -> Vec<u8> {
        let mut b = vec![PAGE_ELEMENT_DESCRIPTOR, 0, 0, 0];
        b.extend_from_slice(&generation.to_be_bytes());
        for t in texts {
            b.extend_from_slice(&[0, 0]);
            b.extend_from_slice(&(t.len() as u16).to_be_bytes());
            b.extend_from_slice(t.as_bytes());
        }
        let len = (b.len() - 4) as u16;
        b[2..4].copy_from_slice(&len.to_be_bytes());
        b
    }

    pub(crate) const OVERALL: [u8; 4] = [0x01, 0, 0, 0];

    pub(crate) fn fan_element(code: u8, rpm: u32, speed: u8) -> [u8; 4] {
        let raw = rpm / 10;
        [code, ((raw >> 8) & 0x07) as u8, raw as u8, speed]
    }

    pub(crate) fn enclosure_pages() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let config = config_page(7, &[(0x17, 1), (ELEMENT_COOLING, 2), (0x04, 1)]);
        let status = status_page(
            7,
            &[
                OVERALL,
                [0x01, 0, 0, 0],
                OVERALL,
                fan_element(0x01, 5420, 3),
                [0x02, 0x40, 0, 0],
                OVERALL,
                [0x01, 0, 0x2a, 0],
            ],
        );
        let descriptors = descriptor_page(7, &["", "Disk 0", "", "Fan 1", "Fan 2", "", "Temp"]);
        (config, status, descriptors)
    }

    pub(crate) fn reader(
        pages: (Vec<u8>, Vec<u8>, Vec<u8>),
    ) -> impl Fn(&[u8], usize) -> Result<Vec<u8>> {
        move |cdb: &[u8], _len: usize| match cdb[2] {
            PAGE_CONFIGURATION => Ok(pages.0.clone()),
            PAGE_STATUS => Ok(pages.1.clone()),
            PAGE_ELEMENT_DESCRIPTOR => Ok(pages.2.clone()),
            p => bail!("no page {p:#04x}"),
        }
    }

    #[test]
    fn builds_the_receive_diagnostic_cdb() {
        assert_eq!(
            receive_diagnostic_cdb(0x02),
            [0x1c, 0x01, 0x02, 0x10, 0x00, 0]
        );
    }

    #[test]
    fn parses_type_headers_across_subenclosures() {
        let mut b = vec![PAGE_CONFIGURATION, 1, 0, 0, 0, 0, 0, 9];
        b.extend_from_slice(&[0x11, 0, 1, 4, 0, 0, 0, 0]);
        b.extend_from_slice(&[0x11, 1, 1, 0]);
        b.extend_from_slice(&[ELEMENT_COOLING, 4, 0, 0, ELEMENT_COOLING, 2, 1, 5]);
        b.extend_from_slice(b"fans!");
        let len = (b.len() - 4) as u16;
        b[2..4].copy_from_slice(&len.to_be_bytes());
        let c = parse_configuration(&b).unwrap();
        assert_eq!(c.generation, 9);
        assert_eq!(
            c.types,
            vec![
                TypeHeader {
                    element_type: ELEMENT_COOLING,
                    count: 4,
                    subenclosure: 0
                },
                TypeHeader {
                    element_type: ELEMENT_COOLING,
                    count: 2,
                    subenclosure: 1
                },
            ]
        );
    }

    #[test]
    fn reads_cooling_elements_with_names() {
        let fans = read_fans(&reader(enclosure_pages())).unwrap();
        assert_eq!(fans.len(), 2);
        assert_eq!(fans[0].description.as_deref(), Some("Fan 1"));
        assert_eq!(fans[0].status, "ok");
        assert_eq!(fans[0].rpm, Some(5420));
        assert_eq!(fans[0].speed, "third lowest");
        assert!(!fans[0].failed);
        assert_eq!(fans[1].index, 1);
        assert_eq!(fans[1].status, "critical");
        assert!(fans[1].failed);
        assert_eq!(fans[1].rpm, Some(0));
        assert_eq!(fans[1].speed, "stopped");
    }

    #[test]
    fn rpm_uses_all_eleven_bits() {
        let f = cooling_element(0, 0, &fan_element(0x01, 20470, 7));
        assert_eq!(f.rpm, Some(20470));
        assert_eq!(f.speed, "highest");
        let f = cooling_element(0, 0, &[0x05, 0x07, 0xff, 0]);
        assert_eq!((f.status, f.rpm), ("not installed", None));
    }

    #[test]
    fn missing_descriptors_leave_names_out() {
        let (config, status, _) = enclosure_pages();
        let fans = read_fans(&reader((config, status, vec![]))).unwrap();
        assert!(fans.iter().all(|f| f.description.is_none()));
        let (config, status, _) = enclosure_pages();
        let stale = descriptor_page(8, &["", "Disk 0", "", "Fan 1", "Fan 2", "", "Temp"]);
        let fans = read_fans(&reader((config, status, stale))).unwrap();
        assert!(fans.iter().all(|f| f.description.is_none()));
    }

    #[test]
    fn a_generation_that_never_settles_is_an_error() {
        let (config, _, d) = enclosure_pages();
        let status = status_page(8, &[OVERALL]);
        let err = read_fans(&reader((config, status, d))).unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
    }

    #[test]
    fn short_or_wrong_pages_are_refused() {
        assert!(parse_configuration(&[0x01, 0, 0]).is_err());
        assert!(parse_configuration(&status_page(1, &[])).is_err());
        let config = config_page(1, &[(ELEMENT_COOLING, 3)]);
        let c = parse_configuration(&config).unwrap();
        assert!(parse_fans(&c, &status_page(1, &[OVERALL, OVERALL])).is_err());
    }

    #[test]
    fn errors_are_kept_per_enclosure_and_rendered() {
        let list = FanList {
            enclosures: vec![
                EnclosureFans::read(2, &reader(enclosure_pages())),
                EnclosureFans::read(3, &|_: &[u8], _: usize| bail!("no answer")),
            ],
        };
        assert!(list.enclosures[0].error.is_none());
        assert_eq!(list.enclosures[1].error.as_deref(), Some("no answer"));
        let mut out = String::new();
        list.render(&mut out);
        assert!(out.contains("Fan 1"), "{out}");
        assert!(out.contains("5420"), "{out}");
        assert!(out.ends_with("enclosure 3: no answer\n"), "{out}");
    }
}
