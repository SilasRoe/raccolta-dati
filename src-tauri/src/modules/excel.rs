use crate::modules::utils::{close_excel_if_open, parse_date, token_similarity};

use chrono::NaiveDate;
use serde::Serialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tauri::{command, Emitter};
use tauri_plugin_dialog::DialogExt;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ExportRow {
    datum_auftrag: Option<String>,
    nummer_auftrag: Option<String>,
    kunde: Option<String>,
    lieferant: Option<String>,
    produkt: Option<String>,
    menge: Option<f64>,
    waehrung: Option<String>,
    preis: Option<f64>,
    datum_rechnung: Option<String>,
    nummer_rechnung: Option<String>,
    gelieferte_menge: Option<f64>,
    anmerkungen: Option<String>,
}

struct SheetRow {
    row_idx: u32,
    supplier: String,
    order_number: String,
    date: NaiveDate,
}

#[derive(Serialize)]
pub struct LogEntry {
    pub action: String,
    pub row: Option<u32>,
    pub order: String,
}

#[derive(Serialize)]
pub struct ExportResult {
    pub message: String,
    pub log_data: Vec<LogEntry>,
}

#[command]
pub async fn check_excel_access(path: String) -> Result<bool, String> {
    let path_buf = PathBuf::from(&path);

    if !path_buf.exists() {
        return Err("Il file non esiste.".to_string());
    }

    match OpenOptions::new().write(true).open(&path_buf) {
        Ok(_) => Ok(true),
        Err(e) => Err(format!(
            "Accesso negato! Il file è aperto o protetto? ({})",
            e
        )),
    }
}

fn is_1904_system(path: &Path) -> bool {
    if let Ok(file) = fs::File::open(path) {
        if let Ok(mut archive) = ZipArchive::new(file) {
            if let Ok(mut xml_file) = archive.by_name("xl/workbook.xml") {
                let mut contents = String::new();
                if xml_file.read_to_string(&mut contents).is_ok() {
                    return contents.contains("date1904=\"1\"")
                        || contents.contains("date1904=\"true\"");
                }
            }
        }
    }
    false
}

#[command]
pub async fn export_to_excel(
    app: tauri::AppHandle,
    mut data: Vec<ExportRow>,
    file_path: Option<String>,
) -> Result<ExportResult, String> {
    if data.is_empty() {
        return Err("Nessun dato selezionato.".to_string());
    }

    let mut log_data: Vec<LogEntry> = Vec::new();

    data.sort_by(|a, b| {
        let a_is_invoice = a.gelieferte_menge.is_some();
        let b_is_invoice = b.gelieferte_menge.is_some();
        a_is_invoice.cmp(&b_is_invoice)
    });

    let path_buf = if let Some(p) = file_path {
        PathBuf::from(p)
    } else {
        let file_path_opt = app
            .dialog()
            .file()
            .add_filter("Excel", &["xlsx", "xlsm"])
            .blocking_pick_file();

        match file_path_opt {
            Some(p) => p.into_path().map_err(|e| e.to_string())?,
            None => return Err("Nessun file selezionato.".to_string()),
        }
    };

    if let Some(path_str) = path_buf.to_str() {
        close_excel_if_open(path_str);
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    let path = path_buf.as_path();

    if OpenOptions::new().write(true).open(path).is_err() {
        return Err("Accesso negato! Il file è aperto.".to_string());
    }

    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let backup_path = path.with_file_name(format!("{}.bak", file_name));

    fs::copy(path, &backup_path)
        .map_err(|e| format!("Impossibile creare il backup temporaneo: {}", e))?;

    let is_1904 = is_1904_system(path);
    if is_1904 {
        println!("INFO: Datei verwendet 1904-Datumssystem. Daten werden migriert.");
    }

    let date_to_excel = |d: &str| -> Option<f64> {
        parse_date(d).map(|parsed| {
            let epoch = NaiveDate::from_ymd_opt(1899, 12, 30).unwrap();
            (parsed - epoch).num_days() as f64
        })
    };

    // Nur lesend öffnen, um vorhandene Zeilen und Spalten zu analysieren
    let book = umya_spreadsheet::reader::xlsx::read(path)
        .map_err(|e| format!("Errore di lettura: {}", e))?;

    let sheet = book
        .sheet(0)
        .map_err(|_| "Nessun foglio di lavoro trovato.".to_string())?;

    let highest_row = sheet.highest_row();

    let mut header_row = 1;
    let search_limit = highest_row.min(100);
    for r in 1..=search_limit {
        let cell_val = sheet.value((4, r));
        if cell_val.trim().eq_ignore_ascii_case("Casa Estera") {
            header_row = r;
            break;
        }
    }
    let start_data_row = header_row + 1;

    struct ExcelCandidate {
        row_idx: u32,
        product_norm: String,
        qty: f64,
        has_invoice: bool,
    }

    let mut order_map: HashMap<String, Vec<ExcelCandidate>> = HashMap::new();
    let mut existing_rows_for_sorting: Vec<SheetRow> = Vec::with_capacity(highest_row as usize);

    if highest_row >= start_data_row {
        for r in start_data_row..=highest_row {
            let s_val = sheet.value((4, r)).to_lowercase();
            let d_val = sheet.value((1, r));
            let o_val = sheet.value((2, r)).trim().to_lowercase();
            let p_name = sheet.value((5, r)).to_string();
            let qty_val = sheet.value((6, r)).parse::<f64>().unwrap_or(0.0);

            existing_rows_for_sorting.push(SheetRow {
                row_idx: r,
                supplier: s_val,
                order_number: o_val.clone(),
                date: parse_date(&d_val)
                    .unwrap_or_else(|| NaiveDate::from_ymd_opt(2200, 1, 1).unwrap()),
            });

            if !o_val.is_empty() {
                let inv_qty_str = sheet.value((12, r));
                let has_invoice = !inv_qty_str.trim().is_empty();

                order_map.entry(o_val).or_default().push(ExcelCandidate {
                    row_idx: r,
                    product_norm: p_name,
                    qty: qty_val,
                    has_invoice,
                });
            }
        }
    }

    let mut row_updates: HashMap<u32, ExportRow> = HashMap::new();
    let mut rows_to_insert: Vec<ExportRow> = Vec::new();
    let mut updated_count = 0;

    let total_ops = data.len();
    let mut current_progress = 0;

    for row in data {
        let order_nr = row
            .nummer_auftrag
            .clone()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let prod_name = row.produkt.clone().unwrap_or_default();

        let mut best_match_excel: Option<u32> = None;
        let mut best_score_excel: f64 = -1.0;
        let mut best_cand_idx: Option<usize> = None;

        if let (Some(_inv_price), Some(inv_qty)) = (row.preis, row.gelieferte_menge) {
            if let Some(candidates) = order_map.get(&order_nr) {
                for (i, cand) in candidates.iter().enumerate() {
                    if cand.has_invoice {
                        continue;
                    }

                    let qty_diff_abs = (cand.qty - inv_qty).abs();
                    let qty_diff_rel = if cand.qty > 0.0 {
                        qty_diff_abs / cand.qty
                    } else {
                        1.0
                    };

                    if qty_diff_rel > 0.5 {
                        continue;
                    }

                    let name_sim = token_similarity(&prod_name, &cand.product_norm);
                    let qty_score = (1.0 - qty_diff_rel).max(0.0);
                    let total_score = (qty_score * 10.0) + (name_sim * 5.0);

                    if total_score > best_score_excel {
                        best_score_excel = total_score;
                        best_match_excel = Some(cand.row_idx);
                        best_cand_idx = Some(i);
                    }
                }
            }
        } else if let Some(candidates) = order_map.get(&order_nr) {
            let mut best_score_order = 0.5;
            for (i, cand) in candidates.iter().enumerate() {
                let name_sim = token_similarity(&prod_name, &cand.product_norm);
                if name_sim > best_score_order {
                    best_score_order = name_sim;
                    best_match_excel = Some(cand.row_idx);
                    best_cand_idx = Some(i);
                }
            }
        }

        if let Some(idx) = best_cand_idx {
            if let Some(candidates) = order_map.get_mut(&order_nr) {
                candidates[idx].has_invoice = true;
            }
        }

        if let Some(row_idx) = best_match_excel {
            let entry = row_updates.entry(row_idx).or_insert_with(|| ExportRow {
                datum_auftrag: None,
                nummer_auftrag: None,
                kunde: None,
                lieferant: None,
                produkt: None,
                menge: None,
                waehrung: None,
                preis: None,
                datum_rechnung: None,
                nummer_rechnung: None,
                gelieferte_menge: None,
                anmerkungen: None,
            });
            if row.menge.is_some() {
                entry.menge = row.menge;
            }
            if row.waehrung.is_some() {
                entry.waehrung = row.waehrung.clone();
            }
            if row.preis.is_some() {
                entry.preis = row.preis;
            }
            if row.datum_rechnung.is_some() {
                entry.datum_rechnung = row.datum_rechnung.clone();
            }
            if row.nummer_rechnung.is_some() {
                entry.nummer_rechnung = row.nummer_rechnung.clone();
            }
            if row.gelieferte_menge.is_some() {
                entry.gelieferte_menge = row.gelieferte_menge;
            }
            if row.anmerkungen.is_some() {
                entry.anmerkungen = row.anmerkungen.clone();
            }

            log_data.push(LogEntry {
                action: "Aggiornato".to_string(),
                row: Some(row_idx),
                order: order_nr.clone(),
            });

            updated_count += 1;
        } else {
            let mut found_in_pending = false;

            if let (Some(_inv_price), Some(inv_qty)) = (row.preis, row.gelieferte_menge) {
                let mut best_idx_pending = None;
                let mut best_score_pending = -1.0;

                for (idx, pending) in rows_to_insert.iter().enumerate() {
                    if pending.gelieferte_menge.is_some() {
                        continue;
                    }

                    let pending_nr = pending
                        .nummer_auftrag
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .to_lowercase();
                    if pending_nr != order_nr {
                        continue;
                    }

                    let pending_qty = pending.menge.unwrap_or(0.0);
                    let qty_diff_abs = (pending_qty - inv_qty).abs();
                    let qty_diff_rel = if pending_qty > 0.0 {
                        qty_diff_abs / pending_qty
                    } else {
                        1.0
                    };

                    if qty_diff_rel > 0.5 {
                        continue;
                    }

                    let pending_name = pending.produkt.as_deref().unwrap_or("");
                    let name_sim = token_similarity(&prod_name, pending_name);

                    let qty_score = (1.0 - qty_diff_rel).max(0.0);
                    let total_score = (qty_score * 10.0) + (name_sim * 5.0);

                    if total_score > best_score_pending {
                        best_score_pending = total_score;
                        best_idx_pending = Some(idx);
                    }
                }

                if let Some(idx) = best_idx_pending {
                    let target = &mut rows_to_insert[idx];
                    target.datum_rechnung = row.datum_rechnung.clone();
                    target.nummer_rechnung = row.nummer_rechnung.clone();
                    target.gelieferte_menge = Some(inv_qty);

                    if let Some(inv_p) = row.preis {
                        target.preis = Some(inv_p);
                    }

                    if let Some(note) = &row.anmerkungen {
                        if target.anmerkungen.is_none() {
                            target.anmerkungen = Some(note.clone());
                        }
                    }
                    found_in_pending = true;

                    log_data.push(LogEntry {
                        action: "Aggiornato".to_string(),
                        row: None,
                        order: order_nr.clone(),
                    });

                    updated_count += 1;
                }
            }

            if !found_in_pending {
                rows_to_insert.push(row);
            }
        }

        current_progress += 1;
        if current_progress % 10 == 0 {
            let _ = app.emit(
                "excel-progress",
                json!({ "current": current_progress, "total": total_ops }),
            );
        }
    }

    drop(book);

    let mut insertions: BTreeMap<u32, Vec<ExportRow>> = BTreeMap::new();

    if !rows_to_insert.is_empty() {
        rows_to_insert.sort_by(|a, b| {
            let res_l = a
                .lieferant
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b.lieferant.as_deref().unwrap_or("").to_lowercase());
            if res_l != std::cmp::Ordering::Equal {
                return res_l;
            }

            let date_a = parse_date(a.datum_auftrag.as_deref().unwrap_or_default());
            let date_b = parse_date(b.datum_auftrag.as_deref().unwrap_or_default());
            let res_d = date_a.cmp(&date_b);
            if res_d != std::cmp::Ordering::Equal {
                return res_d;
            }

            a.nummer_auftrag
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .cmp(&b.nummer_auftrag.as_deref().unwrap_or("").to_lowercase())
        });

        for new_row in rows_to_insert.iter() {
            let target_supplier = new_row
                .lieferant
                .as_deref()
                .unwrap_or_default()
                .to_lowercase();
            let target_order = new_row
                .nummer_auftrag
                .as_deref()
                .unwrap_or_default()
                .to_lowercase();
            let target_date = parse_date(new_row.datum_auftrag.as_deref().unwrap_or_default())
                .unwrap_or_else(|| NaiveDate::from_ymd_opt(1900, 1, 1).unwrap());

            let mut insert_at = highest_row + 1;
            if insert_at < start_data_row {
                insert_at = start_data_row;
            }

            let mut found_supplier_block = false;
            for ex in &existing_rows_for_sorting {
                if ex.supplier == target_supplier {
                    found_supplier_block = true;
                    if ex.date > target_date {
                        insert_at = ex.row_idx;
                        break;
                    } else if ex.date == target_date && ex.order_number > target_order {
                        insert_at = ex.row_idx;
                        break;
                    }
                } else if found_supplier_block {
                    insert_at = ex.row_idx;
                    break;
                } else if ex.supplier > target_supplier {
                    insert_at = ex.row_idx;
                    break;
                }
            }

            insertions
                .entry(insert_at)
                .or_default()
                .push(new_row.clone());
        }
    }

    let inserted_count = rows_to_insert.len() as u32;

    patch_workbook_in_place(
        &backup_path,
        path,
        start_data_row,
        is_1904,
        &row_updates,
        &insertions,
        inserted_count,
        &date_to_excel,
        &mut log_data,
    )?;

    let _ = app.emit(
        "excel-progress",
        json!({ "current": total_ops, "total": total_ops }),
    );

    if backup_path.exists() {
        if let Err(e) = fs::remove_file(&backup_path) {
            println!("⚠️ Warning: Konnte temporäres Backup nicht löschen: {}", e);
        }
    }

    Ok(ExportResult {
        message: format!(
            "Finito: {} aggiornati, {} nuovi inseriti.",
            updated_count, inserted_count
        ),
        log_data,
    })
}

// ============================================================================
// Direktes XML-Patching innerhalb der Original-.xlsx/.xlsm-Datei
// ============================================================================

#[derive(Clone)]
struct XmlCell {
    col_idx: u32,
    style: Option<String>,
    cell_type: Option<String>,
    formula: Option<String>,
    formula_attrs: String,
    value_xml: Option<String>,
    inline_xml: Option<String>,
}

#[derive(Clone)]
struct XmlRow {
    row_idx: u32,
    other_attrs: String,
    cells: BTreeMap<u32, XmlCell>,
}

fn col_letters_to_idx(letters: &str) -> u32 {
    let mut idx = 0u32;
    for b in letters.bytes() {
        if b.is_ascii_uppercase() {
            idx = idx * 26 + ((b - b'A') as u32 + 1);
        }
    }
    idx
}

fn col_idx_to_letters(mut idx: u32) -> String {
    let mut chars = Vec::new();
    while idx > 0 {
        let rem = ((idx - 1) % 26) as u8;
        chars.push((b'A' + rem) as char);
        idx = (idx - 1) / 26;
    }
    chars.iter().rev().collect()
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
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

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn get_attr(tag: &str, attr_name: &str) -> Option<String> {
    let pattern = format!("{}=\"", attr_name);
    let mut search_from = 0;
    while let Some(rel_pos) = tag[search_from..].find(&pattern) {
        let abs_pos = search_from + rel_pos;
        let prev_ok = abs_pos == 0
            || matches!(
                tag.as_bytes()[abs_pos - 1],
                b' ' | b'\t' | b'\r' | b'\n' | b'<'
            );
        if prev_ok {
            let val_start = abs_pos + pattern.len();
            if let Some(val_end_rel) = tag[val_start..].find('"') {
                return Some(tag[val_start..val_start + val_end_rel].to_string());
            }
        }
        search_from = abs_pos + pattern.len();
    }
    None
}

fn strip_attr(tag_inner: &str, attr_name: &str) -> String {
    let pattern = format!("{}=\"", attr_name);
    let mut result = tag_inner.to_string();
    while let Some(pos) = result.find(&pattern) {
        let prev_ok =
            pos == 0 || matches!(result.as_bytes()[pos - 1], b' ' | b'\t' | b'\r' | b'\n');
        if !prev_ok {
            break;
        }
        let val_start = pos + pattern.len();
        let Some(val_end_rel) = result[val_start..].find('"') else {
            break;
        };
        let remove_start = if pos > 0 && result.as_bytes()[pos - 1] == b' ' {
            pos - 1
        } else {
            pos
        };
        result.replace_range(remove_start..val_start + val_end_rel + 1, "");
    }
    result
}

fn shift_formula_rows(formula: &str, delta: i32, min_row: u32) -> String {
    if delta == 0 || formula.is_empty() {
        return formula.to_string();
    }

    let bytes = formula.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 8);
    let mut i = 0;
    let mut in_double_quotes = false;
    let mut in_single_quotes = false;

    while i < len {
        let b = bytes[i];
        if b == b'"' && !in_single_quotes {
            in_double_quotes = !in_double_quotes;
            out.push('"');
            i += 1;
            continue;
        }
        if b == b'\'' && !in_double_quotes {
            in_single_quotes = !in_single_quotes;
            out.push('\'');
            i += 1;
            continue;
        }
        if in_double_quotes || in_single_quotes {
            let ch = formula[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        let prev_is_ident = i > 0
            && (bytes[i - 1].is_ascii_alphanumeric()
                || bytes[i - 1] == b'_'
                || bytes[i - 1] == b'.');

        if !prev_is_ident && (b == b'$' || b.is_ascii_uppercase()) {
            let start = i;
            let mut pos = i;
            if bytes[pos] == b'$' {
                pos += 1;
            }
            let col_start = pos;
            while pos < len && bytes[pos].is_ascii_uppercase() {
                pos += 1;
            }
            let col_len = pos - col_start;
            if (1..=3).contains(&col_len) && pos < len {
                let row_locked = bytes[pos] == b'$';
                if row_locked {
                    pos += 1;
                }
                let row_start = pos;
                while pos < len && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                let row_len = pos - row_start;
                let next_is_ident = pos < len
                    && (bytes[pos].is_ascii_alphanumeric()
                        || bytes[pos] == b'_'
                        || bytes[pos] == b'(');

                if row_len > 0 && !next_is_ident {
                    if let Ok(row_num) = formula[row_start..pos].parse::<u32>() {
                        if !row_locked && row_num >= min_row {
                            let new_row = (row_num as i32 + delta).max(1) as u32;
                            out.push_str(&formula[start..row_start]);
                            out.push_str(&new_row.to_string());
                            i = pos;
                            continue;
                        }
                    }
                    out.push_str(&formula[start..pos]);
                    i = pos;
                    continue;
                }
            }
        }

        let ch = formula[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn parse_cell_xml(cell_xml: &str) -> Option<XmlCell> {
    let open_end = cell_xml.find('>')?;
    let is_self_closing = cell_xml[..open_end].ends_with('/');
    let open_tag = &cell_xml[..=open_end];

    let coord = get_attr(open_tag, "r")?;
    let digit_pos = coord.find(|c: char| c.is_ascii_digit())?;
    let col_idx = col_letters_to_idx(&coord[..digit_pos]);
    if col_idx == 0 {
        return None;
    }

    let style = get_attr(open_tag, "s");
    let cell_type = get_attr(open_tag, "t");

    if is_self_closing {
        return Some(XmlCell {
            col_idx,
            style,
            cell_type,
            formula: None,
            formula_attrs: String::new(),
            value_xml: None,
            inline_xml: None,
        });
    }

    let inner = &cell_xml[open_end + 1..cell_xml.len() - 4]; // vor </c>

    let mut formula = None;
    let mut formula_attrs = String::new();
    if let Some(f_start) = inner.find("<f") {
        if let Some(f_open_end_rel) = inner[f_start..].find('>') {
            let f_open_end = f_start + f_open_end_rel;
            let f_open_tag = &inner[f_start..=f_open_end];
            let attrs_raw = f_open_tag
                .trim_start_matches("<f")
                .trim_end_matches('>')
                .trim_end_matches('/')
                .trim();
            formula_attrs = attrs_raw.to_string();

            if f_open_tag.ends_with("/>") {
                formula = Some(String::new());
            } else if let Some(f_close_rel) = inner[f_open_end + 1..].find("</f>") {
                let raw_f = &inner[f_open_end + 1..f_open_end + 1 + f_close_rel];
                formula = Some(unescape_xml(raw_f));
            }
        }
    }

    let mut value_xml = None;
    if let Some(v_start) = inner.find("<v>") {
        if let Some(v_end_rel) = inner[v_start + 3..].find("</v>") {
            value_xml = Some(inner[v_start + 3..v_start + 3 + v_end_rel].to_string());
        }
    }

    let mut inline_xml = None;
    if let Some(is_start) = inner.find("<is>") {
        if let Some(is_end_rel) = inner[is_start..].find("</is>") {
            inline_xml = Some(inner[is_start..is_start + is_end_rel + 5].to_string());
        }
    }

    Some(XmlCell {
        col_idx,
        style,
        cell_type,
        formula,
        formula_attrs,
        value_xml,
        inline_xml,
    })
}

fn parse_sheet_rows(sheet_data_inner: &str) -> Vec<XmlRow> {
    let mut rows = Vec::new();
    let mut pos = 0;

    while let Some(r_rel) = sheet_data_inner[pos..].find("<row") {
        let r_start = pos + r_rel;
        let Some(open_end_rel) = sheet_data_inner[r_start..].find('>') else {
            break;
        };
        let open_end = r_start + open_end_rel;
        let open_tag = &sheet_data_inner[r_start..=open_end];

        let row_idx = get_attr(open_tag, "r")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0);

        let inner_attrs = open_tag
            .trim_start_matches("<row")
            .trim_end_matches('>')
            .trim_end_matches('/');
        let other_attrs = strip_attr(inner_attrs, "r").trim().to_string();

        if open_tag.ends_with("/>") {
            if row_idx > 0 {
                rows.push(XmlRow {
                    row_idx,
                    other_attrs,
                    cells: BTreeMap::new(),
                });
            }
            pos = open_end + 1;
            continue;
        }

        let Some(close_rel) = sheet_data_inner[open_end + 1..].find("</row>") else {
            break;
        };
        let row_inner = &sheet_data_inner[open_end + 1..open_end + 1 + close_rel];

        let mut cells = BTreeMap::new();
        let mut c_pos = 0;
        while let Some(c_rel) = row_inner[c_pos..].find("<c ") {
            let c_start = c_pos + c_rel;
            let Some(c_open_end_rel) = row_inner[c_start..].find('>') else {
                break;
            };
            let c_open_end = c_start + c_open_end_rel;
            if row_inner[..=c_open_end].ends_with("/>") {
                if let Some(cell) = parse_cell_xml(&row_inner[c_start..=c_open_end]) {
                    cells.insert(cell.col_idx, cell);
                }
                c_pos = c_open_end + 1;
            } else if let Some(c_close_rel) = row_inner[c_open_end + 1..].find("</c>") {
                let c_end = c_open_end + 1 + c_close_rel + 4;
                if let Some(cell) = parse_cell_xml(&row_inner[c_start..c_end]) {
                    cells.insert(cell.col_idx, cell);
                }
                c_pos = c_end;
            } else {
                break;
            }
        }

        if row_idx > 0 {
            rows.push(XmlRow {
                row_idx,
                other_attrs,
                cells,
            });
        }

        pos = open_end + 1 + close_rel + 6;
    }

    rows
}

fn expand_shared_formulas(rows: &mut [XmlRow]) {
    let mut masters: HashMap<String, (u32, String)> = HashMap::new();

    for row in rows.iter() {
        for cell in row.cells.values() {
            if let Some(f_text) = &cell.formula {
                if cell.formula_attrs.contains("t=\"shared\"") && !f_text.is_empty() {
                    let fake_tag = format!("<f {}>", cell.formula_attrs);
                    if let Some(si) = get_attr(&fake_tag, "si") {
                        masters.insert(si, (row.row_idx, f_text.clone()));
                    }
                }
            }
        }
    }

    if masters.is_empty() {
        return;
    }

    for row in rows.iter_mut() {
        for cell in row.cells.values_mut() {
            if cell.formula.is_some() && cell.formula_attrs.contains("t=\"shared\"") {
                let fake_tag = format!("<f {}>", cell.formula_attrs);
                if let Some(si) = get_attr(&fake_tag, "si") {
                    if let Some((master_row, master_formula)) = masters.get(&si) {
                        let delta = row.row_idx as i32 - *master_row as i32;
                        cell.formula = Some(shift_formula_rows(master_formula, delta, 1));
                    }
                }
                let mut cleaned = strip_attr(&cell.formula_attrs, "t");
                cleaned = strip_attr(&cleaned, "ref");
                cleaned = strip_attr(&cleaned, "si");
                cell.formula_attrs = cleaned.trim().to_string();
            }
        }
    }
}

fn set_cell_number(cell: &mut XmlCell, num: f64) {
    cell.formula = None;
    cell.formula_attrs.clear();
    cell.cell_type = None;
    cell.inline_xml = None;
    cell.value_xml = Some(num.to_string());
}

fn set_cell_inline_str(cell: &mut XmlCell, text: &str) {
    cell.formula = None;
    cell.formula_attrs.clear();
    cell.cell_type = Some("inlineStr".to_string());
    cell.value_xml = None;
    let escaped = escape_xml(text);
    if text.starts_with(' ') || text.ends_with(' ') {
        cell.inline_xml = Some(format!(
            "<is><t xml:space=\"preserve\">{}</t></is>",
            escaped
        ));
    } else {
        cell.inline_xml = Some(format!("<is><t>{}</t></is>", escaped));
    }
}

fn render_cell_xml(row_idx: u32, cell: &XmlCell) -> String {
    let coord = format!("{}{}", col_idx_to_letters(cell.col_idx), row_idx);
    let mut open = format!("<c r=\"{}\"", coord);
    if let Some(s) = &cell.style {
        open.push_str(&format!(" s=\"{}\"", s));
    }
    if let Some(t) = &cell.cell_type {
        open.push_str(&format!(" t=\"{}\"", t));
    }

    let has_content =
        cell.formula.is_some() || cell.value_xml.is_some() || cell.inline_xml.is_some();
    if !has_content {
        open.push_str("/>");
        return open;
    }

    open.push('>');
    if let Some(f) = &cell.formula {
        if cell.formula_attrs.is_empty() {
            open.push_str(&format!("<f>{}</f>", escape_xml(f)));
        } else {
            open.push_str(&format!("<f {}>{}</f>", cell.formula_attrs, escape_xml(f)));
        }
    }
    if let Some(v) = &cell.value_xml {
        open.push_str(&format!("<v>{}</v>", v));
    }
    if let Some(is_xml) = &cell.inline_xml {
        open.push_str(is_xml);
    }
    open.push_str("</c>");
    open
}

fn render_sheet_rows(rows: &[XmlRow]) -> String {
    let mut out = String::new();
    for row in rows {
        if row.other_attrs.is_empty() {
            out.push_str(&format!("<row r=\"{}\">", row.row_idx));
        } else {
            out.push_str(&format!("<row r=\"{}\" {}>", row.row_idx, row.other_attrs));
        }
        for cell in row.cells.values() {
            out.push_str(&render_cell_xml(row.row_idx, cell));
        }
        out.push_str("</row>");
    }
    out
}

fn expand_range_end_row(xml: &str, inserted_rows: u32) -> String {
    if inserted_rows == 0 {
        return xml.to_string();
    }
    let Some(ref_pos) = xml.find("ref=\"") else {
        return xml.to_string();
    };
    let val_start = ref_pos + 5;
    let Some(val_end_rel) = xml[val_start..].find('"') else {
        return xml.to_string();
    };
    let range = &xml[val_start..val_start + val_end_rel];

    let Some(colon_pos) = range.find(':') else {
        return xml.to_string();
    };
    let end_cell = &range[colon_pos + 1..];
    let digit_idx = end_cell
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(end_cell.len());
    let (col_part, row_part) = end_cell.split_at(digit_idx);

    let Ok(old_end_row) = row_part.parse::<u32>() else {
        return xml.to_string();
    };

    let new_range = format!(
        "{}:{}{}",
        &range[..colon_pos],
        col_part,
        old_end_row + inserted_rows
    );

    let mut out = String::with_capacity(xml.len() + 8);
    out.push_str(&xml[..val_start]);
    out.push_str(&new_range);
    out.push_str(&xml[val_start + val_end_rel..]);
    out
}

fn patch_sheet1_xml<F>(
    orig_sheet_xml: &str,
    start_data_row: u32,
    is_1904: bool,
    row_updates: &HashMap<u32, ExportRow>,
    insertions: &BTreeMap<u32, Vec<ExportRow>>,
    inserted_count: u32,
    date_to_excel: &F,
    log_data: &mut Vec<LogEntry>,
) -> Result<String, String>
where
    F: Fn(&str) -> Option<f64>,
{
    let sd_start = orig_sheet_xml
        .find("<sheetData")
        .ok_or("Struttura sheetData non trovata in sheet1.xml")?;
    let sd_open_end_rel = orig_sheet_xml[sd_start..]
        .find('>')
        .ok_or("Tag sheetData non valido")?;
    let sd_open_end = sd_start + sd_open_end_rel;

    let (prefix_end, inner_xml, suffix_start) = if orig_sheet_xml[..=sd_open_end].ends_with("/>") {
        (sd_start, "", sd_open_end + 1)
    } else {
        let sd_close_rel = orig_sheet_xml[sd_open_end + 1..]
            .find("</sheetData>")
            .ok_or("Chiusura </sheetData> non trovata")?;
        (
            sd_start,
            &orig_sheet_xml[sd_open_end + 1..sd_open_end + 1 + sd_close_rel],
            sd_open_end + 1 + sd_close_rel + 12,
        )
    };

    let mut prefix = orig_sheet_xml[..prefix_end].to_string();
    let mut suffix = orig_sheet_xml[suffix_start..].to_string();

    if inserted_count > 0 {
        if let Some(dim_pos) = prefix.find("<dimension ") {
            let head = &prefix[..dim_pos];
            let tail = expand_range_end_row(&prefix[dim_pos..], inserted_count);
            prefix = format!("{}{}", head, tail);
        }
        if let Some(af_pos) = suffix.find("<autoFilter ") {
            let head = &suffix[..af_pos];
            let tail = expand_range_end_row(&suffix[af_pos..], inserted_count);
            suffix = format!("{}{}", head, tail);
        }
    }

    let mut rows = parse_sheet_rows(inner_xml);
    expand_shared_formulas(&mut rows);

    // 1904-Datumssystem auf bestehenden Zeilen migrieren
    if is_1904 {
        for row in rows.iter_mut() {
            if row.row_idx >= start_data_row {
                for col in [1, 10, 17] {
                    if let Some(cell) = row.cells.get_mut(&col) {
                        if cell.formula.is_none() {
                            if let Some(v_str) = &cell.value_xml {
                                if let Ok(v_num) = v_str.parse::<f64>() {
                                    if v_num > 30000.0 {
                                        cell.value_xml = Some((v_num + 1462.0).to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Vorlagezeile bestimmen (für Stile und Formeln)
    let template_row: Option<XmlRow> = rows
        .iter()
        .find(|r| {
            r.row_idx >= start_data_row
                && r.cells
                    .get(&2)
                    .map(|c| c.value_xml.is_some() || c.inline_xml.is_some())
                    .unwrap_or(false)
        })
        .cloned()
        .or_else(|| rows.iter().find(|r| r.row_idx >= start_data_row).cloned());

    // Bestehende Zeilen aktualisieren
    for row in rows.iter_mut() {
        if let Some(upd) = row_updates.get(&row.row_idx) {
            if let Some(v) = upd.menge {
                set_cell_number(
                    get_or_create_cell(&mut row.cells, 6, template_row.as_ref()),
                    v,
                );
            }
            if let Some(v) = &upd.waehrung {
                set_cell_inline_str(
                    get_or_create_cell(&mut row.cells, 7, template_row.as_ref()),
                    v,
                );
            }
            if let Some(v) = upd.preis {
                set_cell_number(
                    get_or_create_cell(&mut row.cells, 8, template_row.as_ref()),
                    v,
                );
            }
            if let Some(v) = &upd.datum_rechnung {
                let cell = get_or_create_cell(&mut row.cells, 10, template_row.as_ref());
                if let Some(excel_date) = date_to_excel(v) {
                    set_cell_number(cell, excel_date);
                } else {
                    set_cell_inline_str(cell, v);
                }
            }
            if let Some(v) = &upd.nummer_rechnung {
                set_cell_inline_str(
                    get_or_create_cell(&mut row.cells, 11, template_row.as_ref()),
                    v,
                );
            }
            if let Some(v) = upd.gelieferte_menge {
                set_cell_number(
                    get_or_create_cell(&mut row.cells, 12, template_row.as_ref()),
                    v,
                );
            }
            if let Some(v) = &upd.anmerkungen {
                set_cell_inline_str(
                    get_or_create_cell(&mut row.cells, 18, template_row.as_ref()),
                    v,
                );
            }

            // Gecachte Formelwerte in dieser Zeile leeren, damit Excel sie neu berechnet
            for cell in row.cells.values_mut() {
                if cell.formula.is_some() {
                    cell.value_xml = None;
                    if matches!(cell.cell_type.as_deref(), Some("str") | Some("e")) {
                        cell.cell_type = None;
                    }
                }
            }
        }
    }

    // Neue Zeilen von unten nach oben einfügen (analog zum bisherigen Verhalten)
    for (insert_at_ref, batch) in insertions.iter().rev() {
        let insert_at = *insert_at_ref;
        let count = batch.len() as u32;

        // Vorlagezeile möglichst direkt oberhalb/unterhalb der Einfügeposition wählen
        let local_template = rows
            .iter()
            .rev()
            .find(|r| {
                r.row_idx >= start_data_row
                    && r.row_idx < insert_at
                    && r.cells
                        .get(&2)
                        .map(|c| c.value_xml.is_some() || c.inline_xml.is_some())
                        .unwrap_or(false)
            })
            .cloned()
            .or_else(|| {
                rows.iter()
                    .find(|r| {
                        r.row_idx >= insert_at
                            && r.cells
                                .get(&2)
                                .map(|c| c.value_xml.is_some() || c.inline_xml.is_some())
                                .unwrap_or(false)
                    })
                    .cloned()
            })
            .or_else(|| template_row.clone());

        // Bestehende Zeilen >= insert_at nach unten verschieben und Formeln anpassen
        for row in rows.iter_mut() {
            if row.row_idx >= insert_at {
                row.row_idx += count;
            }
            for cell in row.cells.values_mut() {
                if let Some(f) = &cell.formula {
                    let shifted = shift_formula_rows(f, count as i32, insert_at);
                    if shifted != *f {
                        cell.formula = Some(shifted);
                        cell.value_xml = None;
                        if matches!(cell.cell_type.as_deref(), Some("str") | Some("e")) {
                            cell.cell_type = None;
                        }
                    }
                }
            }
        }

        let mut new_xml_rows = Vec::with_capacity(batch.len());

        for (i, row_data) in batch.iter().enumerate() {
            let r = insert_at + i as u32;

            let order_log = row_data
                .nummer_auftrag
                .as_deref()
                .unwrap_or("-")
                .to_string();
            log_data.push(LogEntry {
                action: "Aggiunto".to_string(),
                row: Some(r),
                order: order_log,
            });

            let mut cells: BTreeMap<u32, XmlCell> = BTreeMap::new();
            let mut row_other_attrs = String::new();

            if let Some(tmpl) = &local_template {
                row_other_attrs = tmpl.other_attrs.clone();
                let formula_delta = r as i32 - tmpl.row_idx as i32;

                for (&col, tmpl_cell) in &tmpl.cells {
                    let mut cloned = XmlCell {
                        col_idx: col,
                        style: tmpl_cell.style.clone(),
                        cell_type: None,
                        formula: None,
                        formula_attrs: String::new(),
                        value_xml: None,
                        inline_xml: None,
                    };

                    // Alle Formelspalten der Vorlagezeile übernehmen (nicht nur Spalte 13!)
                    let is_input_col =
                        matches!(col, 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 | 10 | 11 | 12 | 18);
                    if !is_input_col {
                        if let Some(f) = &tmpl_cell.formula {
                            cloned.formula = Some(shift_formula_rows(f, formula_delta, 1));
                            cloned.formula_attrs = tmpl_cell.formula_attrs.clone();
                        }
                    }

                    cells.insert(col, cloned);
                }
            }

            if let Some(v) = &row_data.datum_auftrag {
                let cell = ensure_cell(&mut cells, 1);
                if let Some(excel_date) = date_to_excel(v) {
                    set_cell_number(cell, excel_date);
                } else {
                    set_cell_inline_str(cell, v);
                }
            }
            if let Some(v) = &row_data.nummer_auftrag {
                set_cell_inline_str(ensure_cell(&mut cells, 2), v);
            }
            if let Some(v) = &row_data.kunde {
                set_cell_inline_str(ensure_cell(&mut cells, 3), v);
            }
            if let Some(v) = &row_data.lieferant {
                set_cell_inline_str(ensure_cell(&mut cells, 4), v);
            }
            if let Some(v) = &row_data.produkt {
                set_cell_inline_str(ensure_cell(&mut cells, 5), v);
            }
            if let Some(v) = row_data.menge {
                set_cell_number(ensure_cell(&mut cells, 6), v);
            }
            if let Some(v) = &row_data.waehrung {
                set_cell_inline_str(ensure_cell(&mut cells, 7), v);
            }
            if let Some(v) = row_data.preis {
                set_cell_number(ensure_cell(&mut cells, 8), v);
            }
            if let Some(v) = &row_data.datum_rechnung {
                let cell = ensure_cell(&mut cells, 10);
                if let Some(excel_date) = date_to_excel(v) {
                    set_cell_number(cell, excel_date);
                } else {
                    set_cell_inline_str(cell, v);
                }
            }
            if let Some(v) = &row_data.nummer_rechnung {
                set_cell_inline_str(ensure_cell(&mut cells, 11), v);
            }
            if let Some(v) = row_data.gelieferte_menge {
                set_cell_number(ensure_cell(&mut cells, 12), v);
            }
            if let Some(v) = &row_data.anmerkungen {
                set_cell_inline_str(ensure_cell(&mut cells, 18), v);
            }

            new_xml_rows.push(XmlRow {
                row_idx: r,
                other_attrs: row_other_attrs,
                cells,
            });
        }

        let pos_idx = rows
            .iter()
            .position(|r| r.row_idx > insert_at)
            .unwrap_or(rows.len());
        rows.splice(pos_idx..pos_idx, new_xml_rows);
    }

    let rendered_rows = render_sheet_rows(&rows);
    let mut final_xml =
        String::with_capacity(prefix.len() + rendered_rows.len() + suffix.len() + 32);
    final_xml.push_str(&prefix);
    final_xml.push_str("<sheetData>");
    final_xml.push_str(&rendered_rows);
    final_xml.push_str("</sheetData>");
    final_xml.push_str(&suffix);

    Ok(final_xml)
}

fn get_or_create_cell<'a>(
    cells: &'a mut BTreeMap<u32, XmlCell>,
    col: u32,
    template_row: Option<&XmlRow>,
) -> &'a mut XmlCell {
    cells.entry(col).or_insert_with(|| {
        let style = template_row
            .and_then(|tr| tr.cells.get(&col))
            .and_then(|tc| tc.style.clone());
        XmlCell {
            col_idx: col,
            style,
            cell_type: None,
            formula: None,
            formula_attrs: String::new(),
            value_xml: None,
            inline_xml: None,
        }
    })
}

fn ensure_cell(cells: &mut BTreeMap<u32, XmlCell>, col: u32) -> &mut XmlCell {
    cells.entry(col).or_insert_with(|| XmlCell {
        col_idx: col,
        style: None,
        cell_type: None,
        formula: None,
        formula_attrs: String::new(),
        value_xml: None,
        inline_xml: None,
    })
}

fn patch_workbook_xml(xml: &str, is_1904: bool) -> String {
    let mut out = xml.to_string();
    if is_1904 {
        out = out
            .replace(" date1904=\"1\"", "")
            .replace(" date1904=\"true\"", "");
    }
    // Excel soll Formeln beim Öffnen neu berechnen (Pivot-Tabellen bleiben unberührt)
    if let Some(cp_pos) = out.find("<calcPr ") {
        if let Some(end_rel) = out[cp_pos..].find('>') {
            let tag = &out[cp_pos..=cp_pos + end_rel];
            if !tag.contains("fullCalcOnLoad=") {
                out.insert_str(cp_pos + 8, "fullCalcOnLoad=\"1\" ");
            }
        }
    }
    out
}

fn patch_pivot_source_only(xml: &str, inserted_rows: u32) -> String {
    // KEIN refreshOnLoad="1" setzen, damit geschützte Pivot-Blätter keinen Fehler werfen!
    if inserted_rows == 0 {
        return xml.to_string();
    }
    if let Some(ws_pos) = xml.find("<worksheetSource ") {
        let head = &xml[..ws_pos];
        let tail = expand_range_end_row(&xml[ws_pos..], inserted_rows);
        return format!("{}{}", head, tail);
    }
    xml.to_string()
}

fn patch_workbook_in_place<F>(
    orig_path: &Path,
    target_path: &Path,
    start_data_row: u32,
    is_1904: bool,
    row_updates: &HashMap<u32, ExportRow>,
    insertions: &BTreeMap<u32, Vec<ExportRow>>,
    inserted_count: u32,
    date_to_excel: &F,
    log_data: &mut Vec<LogEntry>,
) -> Result<(), String>
where
    F: Fn(&str) -> Option<f64>,
{
    let orig_file =
        fs::File::open(orig_path).map_err(|e| format!("Impossibile aprire il backup: {}", e))?;
    let mut orig_zip =
        ZipArchive::new(orig_file).map_err(|e| format!("Archivio Excel non valido: {}", e))?;

    let out_file = fs::File::create(target_path)
        .map_err(|e| format!("Impossibile scrivere il file Excel: {}", e))?;
    let mut writer = ZipWriter::new(out_file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    for i in 0..orig_zip.len() {
        let mut entry = orig_zip.by_index(i).map_err(|e| e.to_string())?;
        if !entry.is_file() {
            continue;
        }
        let name = entry.name().map_err(|e| e.to_string())?.into_owned();

        // Veraltete calcChain entfernen, damit Excel sie sauber neu erstellt
        if name == "xl/calcChain.xml" {
            continue;
        }

        let mut raw_bytes = Vec::new();
        entry
            .read_to_end(&mut raw_bytes)
            .map_err(|e| e.to_string())?;

        if name == "xl/worksheets/sheet1.xml" {
            let orig_str = String::from_utf8_lossy(&raw_bytes);
            let patched = patch_sheet1_xml(
                &orig_str,
                start_data_row,
                is_1904,
                row_updates,
                insertions,
                inserted_count,
                date_to_excel,
                log_data,
            )?;
            writer
                .start_file(&name, options)
                .map_err(|e| e.to_string())?;
            writer
                .write_all(patched.as_bytes())
                .map_err(|e| e.to_string())?;
            continue;
        }

        if name == "xl/workbook.xml" {
            let orig_str = String::from_utf8_lossy(&raw_bytes);
            let patched = patch_workbook_xml(&orig_str, is_1904);
            writer
                .start_file(&name, options)
                .map_err(|e| e.to_string())?;
            writer
                .write_all(patched.as_bytes())
                .map_err(|e| e.to_string())?;
            continue;
        }

        if name.starts_with("xl/pivotCache/pivotCacheDefinition") && name.ends_with(".xml") {
            let orig_str = String::from_utf8_lossy(&raw_bytes);
            let patched = patch_pivot_source_only(&orig_str, inserted_count);
            writer
                .start_file(&name, options)
                .map_err(|e| e.to_string())?;
            writer
                .write_all(patched.as_bytes())
                .map_err(|e| e.to_string())?;
            continue;
        }

        if name.starts_with("xl/tables/table") && name.ends_with(".xml") {
            let orig_str = String::from_utf8_lossy(&raw_bytes);
            let patched = expand_range_end_row(&orig_str, inserted_count);
            writer
                .start_file(&name, options)
                .map_err(|e| e.to_string())?;
            writer
                .write_all(patched.as_bytes())
                .map_err(|e| e.to_string())?;
            continue;
        }

        if name == "[Content_Types].xml" {
            let ct_str = String::from_utf8_lossy(&raw_bytes).replace(
                "<Override PartName=\"/xl/calcChain.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.calcChain+xml\"/>",
                "",
            );
            writer
                .start_file(&name, options)
                .map_err(|e| e.to_string())?;
            writer
                .write_all(ct_str.as_bytes())
                .map_err(|e| e.to_string())?;
            continue;
        }

        if name == "xl/_rels/workbook.xml.rels" {
            let mut rels_str = String::from_utf8_lossy(&raw_bytes).to_string();
            if let Some(pos) = rels_str.find("calcChain.xml") {
                if let (Some(tag_start), Some(tag_end)) = (
                    rels_str[..pos].rfind("<Relationship"),
                    rels_str[pos..].find("/>"),
                ) {
                    rels_str.replace_range(tag_start..pos + tag_end + 2, "");
                }
            }
            writer
                .start_file(&name, options)
                .map_err(|e| e.to_string())?;
            writer
                .write_all(rels_str.as_bytes())
                .map_err(|e| e.to_string())?;
            continue;
        }

        // Alle übrigen Dateien (styles.xml, vbaProject.bin, Drawings, PivotTables, ...) 1:1 übernehmen
        writer
            .start_file(&name, options)
            .map_err(|e| e.to_string())?;
        writer.write_all(&raw_bytes).map_err(|e| e.to_string())?;
    }

    writer.finish().map_err(|e| e.to_string())?;
    Ok(())
}
