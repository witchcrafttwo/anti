//! Minimal, zero-dependency, ECMA-376 compliant `.xlsx` (OOXML) workbook writer.
//!
//! Produces true multi-sheet Microsoft Excel `.xlsx` files using standard ZIP STORE
//! entries with IEEE CRC-32 checksums, styled frozen header rows, auto-sized columns,
//! and native numeric vs inline-string cell types — zero external crates required.

#[derive(Debug, Clone)]
pub enum XlsxCell {
    Text(String),
    Number(f64),
    Int(i64),
    Empty,
}

impl XlsxCell {
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text(s.into())
    }

    pub fn num(v: f64) -> Self {
        if v.is_finite() {
            Self::Number(v)
        } else {
            Self::Empty
        }
    }

    pub fn int(v: i64) -> Self {
        Self::Int(v)
    }

    fn display_width(&self) -> usize {
        match self {
            Self::Text(s) => s
                .chars()
                .map(|c| if c.is_ascii() { 1 } else { 2 })
                .sum(),
            Self::Number(v) => format!("{v:.2}").len(),
            Self::Int(v) => v.to_string().len(),
            Self::Empty => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct XlsxSheet {
    pub name: String,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<XlsxCell>>,
}

impl XlsxSheet {
    pub fn new(name: impl Into<String>, headers: Vec<&str>) -> Self {
        Self {
            name: sanitize_sheet_name(&name.into()),
            headers: headers.into_iter().map(|s| s.to_string()).collect(),
            rows: Vec::new(),
        }
    }

    pub fn push_row(&mut self, row: Vec<XlsxCell>) {
        self.rows.push(row);
    }
}

fn sanitize_sheet_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !matches!(c, '\\' | '/' | '?' | '*' | '[' | ']' | ':'))
        .collect();
    let trimmed_outer = cleaned.trim().trim_matches('\'');
    let truncated: String = trimmed_outer.chars().take(31).collect();
    let final_name = truncated.trim().trim_matches('\'');
    if final_name.is_empty() {
        "Sheet".to_string()
    } else {
        final_name.to_string()
    }
}

fn dedup_sheet_name(raw: &str, used_lower: &mut std::collections::HashSet<String>) -> String {
    let base = sanitize_sheet_name(raw);
    if used_lower.insert(base.to_ascii_lowercase()) {
        return base;
    }
    for n in 2..=999usize {
        let suffix = format!("_{n}");
        let max_prefix = 31usize.saturating_sub(suffix.len());
        let prefix: String = base.chars().take(max_prefix).collect();
        let candidate = sanitize_sheet_name(&format!("{prefix}{suffix}"));
        if used_lower.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    base
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        // Strip XML 1.0 illegal control characters
        if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') {
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn col_letters(mut idx_zero: usize) -> String {
    let mut buf = Vec::new();
    loop {
        buf.push((b'A' + (idx_zero % 26) as u8) as char);
        if idx_zero < 26 {
            break;
        }
        idx_zero = idx_zero / 26 - 1;
    }
    buf.into_iter().rev().collect()
}

fn build_sheet_xml(sheet: &XlsxSheet, is_first: bool) -> String {
    let col_count = sheet
        .headers
        .len()
        .max(sheet.rows.iter().map(|r| r.len()).max().unwrap_or(0));

    // Compute comfortable auto-widths (accounting for full-width Japanese characters)
    let mut widths = vec![8usize; col_count];
    for (c_idx, h) in sheet.headers.iter().enumerate() {
        let w: usize = h.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
        widths[c_idx] = widths[c_idx].max(w + 3);
    }
    for row in &sheet.rows {
        for (c_idx, cell) in row.iter().enumerate() {
            if c_idx < widths.len() {
                widths[c_idx] = widths[c_idx].max(cell.display_width() + 2);
            }
        }
    }

    let mut xml = String::with_capacity(4096);
    xml.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n");
    xml.push_str(
        "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\n",
    );
    xml.push_str("<sheetViews><sheetView");
    if is_first {
        xml.push_str(" tabSelected=\"1\"");
    }
    xml.push_str(" workbookViewId=\"0\">");
    if !sheet.headers.is_empty() {
        xml.push_str(
            "<pane ySplit=\"1\" topLeftCell=\"A2\" activePane=\"bottomLeft\" state=\"frozen\"/>",
        );
    }
    xml.push_str("</sheetView></sheetViews>\n");

    if !widths.is_empty() {
        xml.push_str("<cols>");
        for (idx, w) in widths.iter().enumerate() {
            let col_num = idx + 1;
            let clamped = (*w).clamp(10, 48);
            xml.push_str(&format!(
                "<col min=\"{col_num}\" max=\"{col_num}\" width=\"{clamped}\" customWidth=\"1\"/>"
            ));
        }
        xml.push_str("</cols>\n");
    }

    xml.push_str("<sheetData>\n");
    let mut row_num = 1usize;
    if !sheet.headers.is_empty() {
        xml.push_str(&format!("<row r=\"{row_num}\">"));
        for (c_idx, h) in sheet.headers.iter().enumerate() {
            let coord = format!("{}{}", col_letters(c_idx), row_num);
            xml.push_str(&format!(
                "<c r=\"{coord}\" s=\"1\" t=\"inlineStr\"><is><t>{}</t></is></c>",
                xml_escape(h)
            ));
        }
        xml.push_str("</row>\n");
        row_num += 1;
    }

    for row in &sheet.rows {
        xml.push_str(&format!("<row r=\"{row_num}\">"));
        for (c_idx, cell) in row.iter().enumerate() {
            let coord = format!("{}{}", col_letters(c_idx), row_num);
            match cell {
                XlsxCell::Empty => {}
                XlsxCell::Number(v) => {
                    if v.is_finite() {
                        xml.push_str(&format!("<c r=\"{coord}\" s=\"0\"><v>{v}</v></c>"));
                    }
                }
                XlsxCell::Int(v) => {
                    xml.push_str(&format!("<c r=\"{coord}\" s=\"0\"><v>{v}</v></c>"));
                }
                XlsxCell::Text(s) => {
                    if !s.is_empty() {
                        let safe = if matches!(s.chars().next(), Some('=' | '+' | '-' | '@')) {
                            format!("'{s}")
                        } else {
                            s.clone()
                        };
                        xml.push_str(&format!(
                            "<c r=\"{coord}\" s=\"0\" t=\"inlineStr\"><is><t>{}</t></is></c>",
                            xml_escape(&safe)
                        ));
                    }
                }
            }
        }
        xml.push_str("</row>\n");
        row_num += 1;
    }
    xml.push_str("</sheetData>\n</worksheet>\n");
    xml
}

fn build_styles_xml() -> &'static str {
    concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n",
        "<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">",
        "<fonts count=\"2\">",
        "<font><sz val=\"11\"/><color rgb=\"FF0F172A\"/><name val=\"Yu Gothic UI\"/></font>",
        "<font><b/><sz val=\"11\"/><color rgb=\"FFFFFFFF\"/><name val=\"Yu Gothic UI\"/></font>",
        "</fonts>",
        "<fills count=\"3\">",
        "<fill><patternFill patternType=\"none\"/></fill>",
        "<fill><patternFill patternType=\"gray125\"/></fill>",
        "<fill><patternFill patternType=\"solid\"><fgColor rgb=\"FF1E293B\"/><bgColor indexed=\"64\"/></patternFill></fill>",
        "</fills>",
        "<borders count=\"2\">",
        "<border><left/><right/><top/><bottom/><diagonal/></border>",
        "<border>",
        "<left style=\"thin\"><color rgb=\"FFE2E8F0\"/></left>",
        "<right style=\"thin\"><color rgb=\"FFE2E8F0\"/></right>",
        "<top style=\"thin\"><color rgb=\"FFE2E8F0\"/></top>",
        "<bottom style=\"thin\"><color rgb=\"FFE2E8F0\"/></bottom>",
        "<diagonal/>",
        "</border>",
        "</borders>",
        "<cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>",
        "<cellXfs count=\"2\">",
        "<xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"1\" xfId=\"0\" applyBorder=\"1\"/>",
        "<xf numFmtId=\"0\" fontId=\"1\" fillId=\"2\" borderId=\"1\" xfId=\"0\" applyFont=\"1\" applyFill=\"1\" applyBorder=\"1\"/>",
        "</cellXfs>",
        "<cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles>",
        "</styleSheet>\n"
    )
}

/// Builds a complete multi-sheet `.xlsx` file in memory.
pub fn build_xlsx_workbook(sheets: &[XlsxSheet]) -> Vec<u8> {
    let raw_sheets: Vec<XlsxSheet> = if sheets.is_empty() {
        vec![XlsxSheet::new("Sheet1", vec!["データなし"])]
    } else {
        sheets.to_vec()
    };
    let mut used_names = std::collections::HashSet::new();
    let effective_sheets: Vec<XlsxSheet> = raw_sheets
        .into_iter()
        .map(|mut s| {
            s.name = dedup_sheet_name(&s.name, &mut used_names);
            s
        })
        .collect();

    let mut content_types = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\n\
         <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\n\
         <Default Extension=\"xml\" ContentType=\"application/xml\"/>\n\
         <Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\n\
         <Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>\n",
    );

    let mut workbook_xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\n\
         <sheets>\n",
    );

    let mut wb_rels = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n",
    );

    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for (idx, sheet) in effective_sheets.iter().enumerate() {
        let num = idx + 1;
        content_types.push_str(&format!(
            "<Override PartName=\"/xl/worksheets/sheet{num}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\n"
        ));
        workbook_xml.push_str(&format!(
            "<sheet name=\"{}\" sheetId=\"{num}\" r:id=\"rId{num}\"/>\n",
            xml_escape(&sheet.name)
        ));
        wb_rels.push_str(&format!(
            "<Relationship Id=\"rId{num}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{num}.xml\"/>\n"
        ));
        let sheet_xml = build_sheet_xml(sheet, idx == 0);
        files.push((format!("xl/worksheets/sheet{num}.xml"), sheet_xml.into_bytes()));
    }

    let style_rid = effective_sheets.len() + 1;
    wb_rels.push_str(&format!(
        "<Relationship Id=\"rId{style_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\n</Relationships>\n"
    ));
    content_types.push_str("</Types>\n");
    workbook_xml.push_str("</sheets>\n</workbook>\n");

    let root_rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\n\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\n\
        </Relationships>\n";

    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len() + 4);
    entries.push(("[Content_Types].xml".to_string(), content_types.into_bytes()));
    entries.push(("_rels/.rels".to_string(), root_rels.as_bytes().to_vec()));
    entries.push(("xl/workbook.xml".to_string(), workbook_xml.into_bytes()));
    entries.push(("xl/_rels/workbook.xml.rels".to_string(), wb_rels.into_bytes()));
    entries.push(("xl/styles.xml".to_string(), build_styles_xml().as_bytes().to_vec()));
    entries.extend(files);

    pack_zip_store(&entries)
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

/// Packs entries into a standard ZIP archive using STORE (method 0) with IEEE CRC-32.
fn pack_zip_store(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    // Fixed valid MS-DOS timestamp: 2026-01-01 00:00:00
    let dos_time: u16 = 0;
    let dos_date: u16 = ((2026 - 1980) << 9) | (1 << 5) | 1;

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let offset = out.len() as u32;
        let crc = crc32_ieee(data);
        let size = data.len() as u32;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        out.extend_from_slice(&0u16.to_le_bytes()); // compression: STORE
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0x0800u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // STORE
        central.extend_from_slice(&dos_time.to_le_bytes());
        central.extend_from_slice(&dos_date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk number
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);

    // End of central directory record
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk num
    out.extend_from_slice(&0u16.to_le_bytes()); // start disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_standard_check_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn builds_valid_multi_sheet_xlsx_zip_container() {
        let mut s1 = XlsxSheet::new("総合サマリー", vec!["項目", "金額($)"]);
        s1.push_row(vec![XlsxCell::text("口座評価額"), XlsxCell::num(193.51)]);
        let mut s2 = XlsxSheet::new("約定履歴", vec!["銘柄", "損益($)", "メモ"]);
        s2.push_row(vec![
            XlsxCell::text("ETH"),
            XlsxCell::num(-1.78),
            XlsxCell::text("=SUM(A1)"),
        ]);

        let bytes = build_xlsx_workbook(&[s1, s2]);
        // Starts with ZIP PK\x03\x04 and contains EOCD PK\x05\x06
        assert_eq!(&bytes[0..4], b"PK\x03\x04");
        assert!(bytes.windows(4).any(|w| w == b"PK\x05\x06"));
        let as_str = String::from_utf8_lossy(&bytes);
        assert!(as_str.contains("[Content_Types].xml"));
        assert!(as_str.contains("xl/worksheets/sheet1.xml"));
        assert!(as_str.contains("xl/worksheets/sheet2.xml"));
        assert!(as_str.contains("総合サマリー"));
        assert!(as_str.contains("&apos;=SUM(A1)")); // formula neutralized & XML-escaped
        assert_eq!(col_letters(0), "A");
        assert_eq!(col_letters(25), "Z");
        assert_eq!(col_letters(26), "AA");
    }

    #[test]
    fn deduplicates_sheet_names_trims_quotes_and_escapes_all_formula_prefixes() {
        assert_eq!(sanitize_sheet_name("'Quotey'"), "Quotey");
        assert_eq!(sanitize_sheet_name("''''"), "Sheet");

        let mut s1 = XlsxSheet::new("LongDuplicateSheetNameOver25Chars", vec!["メモ"]);
        s1.push_row(vec![
            XlsxCell::text("+1+1"),
            XlsxCell::text("-cmd"),
            XlsxCell::text("@SUM"),
        ]);
        let s2 = XlsxSheet::new("longduplicatesheetnameover25chars", vec!["メモ"]);
        let bytes = build_xlsx_workbook(&[s1, s2]);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("&apos;+1+1"));
        assert!(text.contains("&apos;-cmd"));
        assert!(text.contains("&apos;@SUM"));
        assert!(text.contains("LongDuplicateSheetNameOver25Cha"));
        assert!(text.contains("_2"));
    }
}
