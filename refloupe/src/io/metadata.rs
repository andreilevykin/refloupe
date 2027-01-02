use std::io::Cursor;

use exif::{In, Reader as ExifReader, Tag};
use quick_xml::events::Event as XmlEvent;
use quick_xml::reader::Reader as XmlReader;

/// Редактируемые поля метаданных в боковой шторке.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditableMetadataFields {
    /// Поле `EXIF ImageDescription` / `XMP dc:description` / `IPTC Caption` (как Image Notes в nomacs).
    pub description: String,
    /// Поле `EXIF Artist` / `XMP dc:creator` / `IPTC By-line`.
    pub author: String,
    /// Поле `EXIF DateTimeOriginal` (`YYYY:MM:DD HH:MM:SS`).
    pub date_original: String,
}

/// Одна строка таблицы метаданных (`Семейство`, `Поле`, `Значение`).
#[derive(Debug, Clone)]
pub struct MetadataTagRow {
    pub family: &'static str, // "EXIF" | "XMP" | "IPTC"
    pub key_ru: String,
    pub value: String,
}

/// Полный отчёт о метаданных выбранного изображения.
#[derive(Debug, Clone, Default)]
pub struct ImageMetadataReport {
    pub editable: EditableMetadataFields,
    pub has_gps: bool,
    pub exif_count: usize,
    pub xmp_count: usize,
    pub iptc_count: usize,
    pub rows: Vec<MetadataTagRow>,
}

impl ImageMetadataReport {
    #[cfg(test)]
    pub fn total_tags(&self) -> usize {
        self.exif_count + self.xmp_count + self.iptc_count
    }
}

/// Извлекает метаданные `EXIF`, `XMP` и `IPTC` из сырых байтов любого поддерживаемого изображения.
pub fn inspect_metadata_bytes(bytes: &[u8]) -> ImageMetadataReport {
    let mut report = ImageMetadataReport::default();

    // 1. Чтение EXIF через `kamadak-exif` (поддерживает JPEG, PNG eXIf, WebP, TIFF, HEIC/AVIF, RAW)
    if let Ok(exif_data) = ExifReader::new().read_from_container(&mut Cursor::new(bytes)) {
        for field in exif_data.fields() {
            if field.ifd_num == In::THUMBNAIL {
                continue;
            }
            let val = clean_exif_display_string(
                &field.display_value().with_unit(&exif_data).to_string(),
            );
            if val.is_empty() {
                continue;
            }

            if matches!(
                field.tag,
                Tag::GPSLatitude | Tag::GPSLongitude | Tag::GPSAltitude
            ) {
                report.has_gps = true;
            }

            match field.tag {
                Tag::ImageDescription if report.editable.description.is_empty() => {
                    report.editable.description = extract_raw_ascii_or_utf8(field, &val);
                }
                Tag::UserComment if report.editable.description.is_empty() => {
                    let comment = extract_user_comment_utf8(field).unwrap_or_else(|| val.clone());
                    if !comment.trim().is_empty() {
                        report.editable.description = comment;
                    }
                }
                Tag::Artist if report.editable.author.is_empty() => {
                    report.editable.author = extract_raw_ascii_or_utf8(field, &val);
                }
                Tag::DateTimeOriginal if report.editable.date_original.is_empty() => {
                    report.editable.date_original = extract_raw_ascii_or_utf8(field, &val);
                }
                Tag::DateTime if report.editable.date_original.is_empty() => {
                    report.editable.date_original = extract_raw_ascii_or_utf8(field, &val);
                }
                _ => {}
            }

            if let Some(label_ru) = human_exif_tag_name(field.tag) {
                report.exif_count += 1;
                report.rows.push(MetadataTagRow {
                    family: "EXIF",
                    key_ru: label_ru.to_string(),
                    value: truncate_tag_val(&val, 140),
                });
            }
        }
    }

    // 2. Чтение пакета Adobe XMP (`<x:xmpmeta ...> ... </x:xmpmeta>`) через `quick-xml`
    if let Some(xmp_xml) = locate_xmp_packet(bytes) {
        parse_xmp_packet(xmp_xml, &mut report);
    }

    // 3. Чтение сегмента IPTC IIM (`JPEG APP13` / `Photoshop 3.0` -> `8BIM 0x0404`)
    parse_jpeg_iptc_app13(bytes, &mut report);

    report
}

/// Безопасно и без потери качества пикселей удаляет все метаданные (`EXIF`, `GPS`, `XMP`, `IPTC`, комментарии)
/// из контейнеров `JPEG`, `PNG` и `WebP`. Для остальных форматов возвращает `None` (тогда конвертер сохраняет чистую копию из пикселей).
pub fn strip_all_metadata_lossless(ext_lower: &str, bytes: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
    match ext_lower {
        "jpg" | "jpeg" => Ok(Some(strip_jpeg_metadata(bytes)?)),
        "png" => Ok(Some(strip_png_metadata(bytes)?)),
        "webp" => Ok(Some(strip_webp_metadata(bytes)?)),
        _ => Ok(None),
    }
}

/// Записывает отредактированные поля (`Описание/Заметка`, `Автор`, `Дата`) в контейнер `JPEG`, `PNG` или `WebP`
/// без пережатия пикселей изображения (встраивая стандартный `EXIF` с UTF-8 `UserComment` + синхронный пакет `XMP`).
pub fn write_editable_metadata_lossless(
    ext_lower: &str,
    bytes: &[u8],
    fields: &EditableMetadataFields,
) -> anyhow::Result<Option<Vec<u8>>> {
    let tiff_exif = build_minimal_tiff_exif(fields);
    let xmp_xml = build_xmp_packet(fields);

    match ext_lower {
        "jpg" | "jpeg" => {
            let clean = strip_jpeg_metadata(bytes)?;
            Ok(Some(inject_jpeg_exif_and_xmp(
                &clean,
                &tiff_exif,
                xmp_xml.as_bytes(),
            )?))
        }
        "png" => {
            let clean = strip_png_metadata(bytes)?;
            Ok(Some(inject_png_exif_and_xmp(
                &clean,
                &tiff_exif,
                xmp_xml.as_bytes(),
            )?))
        }
        "webp" => {
            let clean = strip_webp_metadata(bytes)?;
            Ok(Some(inject_webp_exif_and_xmp(
                &clean,
                &tiff_exif,
                xmp_xml.as_bytes(),
            )?))
        }
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// JPEG / PNG / WebP Lossless Container Manipulation
// ---------------------------------------------------------------------------

fn strip_jpeg_metadata(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        anyhow::bail!("Некорректный заголовок JPEG");
    }

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&[0xFF, 0xD8]); // SOI

    let mut pos = 2usize;
    while pos + 1 < bytes.len() {
        if bytes[pos] != 0xFF {
            // Дошли до сжатого потока данных
            out.extend_from_slice(&bytes[pos..]);
            break;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;

        // Маркеры без длины или начало скана изображения SOS (0xDA) / EOI (0xD9)
        if marker == 0xD9 {
            out.extend_from_slice(&[0xFF, 0xD9]);
            break;
        }
        if marker == 0xDA {
            // SOS и весь остаток сжатых пикселей JPEG переносим байт-в-байт без перекодирования!
            out.extend_from_slice(&[0xFF, 0xDA]);
            out.extend_from_slice(&bytes[pos..]);
            break;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            out.extend_from_slice(&[0xFF, marker]);
            continue;
        }

        if pos + 2 > bytes.len() {
            anyhow::bail!("Обрезанный сегмент JPEG");
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            anyhow::bail!("Некорректная длина сегмента JPEG");
        }

        let payload = &bytes[pos + 2..pos + seg_len];

        // Удаляем:
        // - APP1 (0xE1: EXIF и XMP)
        // - APP13 (0xED: Photoshop / IPTC)
        // - COM (0xFE: текстовые комментарии)
        // Оставляем APP0 (JFIF), APP2 (ICC цветовой профиль), APP14 (Adobe цветовой маркер) и таблицы DQT/DHT/SOF!
        let should_strip = matches!(marker, 0xE1 | 0xED | 0xFE)
            || (marker == 0xE2 && !payload.starts_with(b"ICC_PROFILE\0"));

        if !should_strip {
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&bytes[pos..pos + seg_len]);
        }

        pos += seg_len;
    }

    Ok(out)
}

fn inject_jpeg_exif_and_xmp(
    clean_jpeg: &[u8],
    tiff_exif: &[u8],
    xmp_utf8: &[u8],
) -> anyhow::Result<Vec<u8>> {
    if clean_jpeg.len() < 4 || clean_jpeg[0] != 0xFF || clean_jpeg[1] != 0xD8 {
        anyhow::bail!("Некорректный буфер JPEG");
    }

    // Вставляем сразу после SOI (или после первого APP0 JFIF, если он идёт первым)
    let mut insert_at = 2usize;
    if clean_jpeg.len() >= 6 && clean_jpeg[2] == 0xFF && clean_jpeg[3] == 0xE0 {
        let app0_len = u16::from_be_bytes([clean_jpeg[4], clean_jpeg[5]]) as usize;
        if 4 + app0_len <= clean_jpeg.len() {
            insert_at = 4 + app0_len;
        }
    }

    let mut out = Vec::with_capacity(clean_jpeg.len() + tiff_exif.len() + xmp_utf8.len() + 64);
    out.extend_from_slice(&clean_jpeg[..insert_at]);

    // 1. Сегмент APP1 EXIF (`Exif\0\0` + TIFF)
    let exif_payload_len = 6 + tiff_exif.len();
    if exif_payload_len + 2 <= u16::MAX as usize {
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((exif_payload_len + 2) as u16).to_be_bytes());
        out.extend_from_slice(b"Exif\0\0");
        out.extend_from_slice(tiff_exif);
    }

    // 2. Сегмент APP1 XMP (`http://ns.adobe.com/xap/1.0/\0` + UTF-8 XML)
    const XMP_NS: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
    let xmp_payload_len = XMP_NS.len() + xmp_utf8.len();
    if xmp_payload_len + 2 <= u16::MAX as usize {
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((xmp_payload_len + 2) as u16).to_be_bytes());
        out.extend_from_slice(XMP_NS);
        out.extend_from_slice(xmp_utf8);
    }

    out.extend_from_slice(&clean_jpeg[insert_at..]);
    Ok(out)
}

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn strip_png_metadata(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    if bytes.len() < 8 || &bytes[..8] != PNG_SIG {
        anyhow::bail!("Некорректная сигнатура PNG");
    }

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(PNG_SIG);

    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([
            bytes[pos],
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
        ]) as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let total_chunk = 12usize
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("Переполнение размера чанка PNG"))?;
        if pos + total_chunk > bytes.len() {
            anyhow::bail!("Обрезанный чанк PNG");
        }

        // Отсекаем метаданные: eXIf, tEXt, zTXt, iTXt, tIME
        let strip = matches!(
            chunk_type,
            b"eXIf" | b"tEXt" | b"zTXt" | b"iTXt" | b"tIME"
        );
        if !strip {
            out.extend_from_slice(&bytes[pos..pos + total_chunk]);
        }

        pos += total_chunk;
        if chunk_type == b"IEND" {
            break;
        }
    }

    Ok(out)
}

fn inject_png_exif_and_xmp(
    clean_png: &[u8],
    tiff_exif: &[u8],
    xmp_utf8: &[u8],
) -> anyhow::Result<Vec<u8>> {
    if clean_png.len() < 33 || &clean_png[..8] != PNG_SIG {
        anyhow::bail!("Некорректный буфер PNG");
    }
    // Первый чанк в PNG — IHDR: вставляем `eXIf` и `iTXt` сразу после IHDR
    let ihdr_len =
        u32::from_be_bytes([clean_png[8], clean_png[9], clean_png[10], clean_png[11]]) as usize;
    let insert_at = 8 + 12 + ihdr_len;
    if insert_at > clean_png.len() {
        anyhow::bail!("Повреждённый чанк IHDR в PNG");
    }

    let mut out = Vec::with_capacity(clean_png.len() + tiff_exif.len() + xmp_utf8.len() + 128);
    out.extend_from_slice(&clean_png[..insert_at]);

    write_png_chunk(&mut out, b"eXIf", tiff_exif);

    // Стандартный iTXt-чанк для XMP: `XML:com.adobe.xmp\0` + compression_flag(0) + method(0) + lang("")\0 + trans("")\0 + xml
    let mut itxt_data = Vec::with_capacity(22 + xmp_utf8.len());
    itxt_data.extend_from_slice(b"XML:com.adobe.xmp\0\0\0\0\0");
    itxt_data.extend_from_slice(xmp_utf8);
    write_png_chunk(&mut out, b"iTXt", &itxt_data);

    out.extend_from_slice(&clean_png[insert_at..]);
    Ok(out)
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = png_crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn png_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn strip_webp_metadata(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        anyhow::bail!("Некорректный заголовок RIFF WEBP");
    }

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(b"RIFF\0\0\0\0WEBP");

    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let padded_len = chunk_len + (chunk_len & 1);
        if pos + 8 + padded_len > bytes.len() {
            break;
        }

        if fourcc == b"VP8X" && chunk_len >= 10 {
            let mut vp8x_payload = bytes[pos + 8..pos + 8 + chunk_len].to_vec();
            // Снимаем флаги наличия EXIF (0x08) и XMP (0x04)
            vp8x_payload[0] &= !(0x08 | 0x04);
            out.extend_from_slice(b"VP8X");
            out.extend_from_slice(&(chunk_len as u32).to_le_bytes());
            out.extend_from_slice(&vp8x_payload);
            if chunk_len & 1 == 1 {
                out.push(0);
            }
        } else if fourcc != b"EXIF" && fourcc != b"XMP " {
            out.extend_from_slice(&bytes[pos..pos + 8 + padded_len]);
        }

        pos += 8 + padded_len;
    }

    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Ok(out)
}

fn inject_webp_exif_and_xmp(
    clean_webp: &[u8],
    tiff_exif: &[u8],
    xmp_utf8: &[u8],
) -> anyhow::Result<Vec<u8>> {
    if clean_webp.len() < 20 || &clean_webp[0..4] != b"RIFF" || &clean_webp[8..12] != b"WEBP" {
        anyhow::bail!("Некорректный буфер WebP");
    }

    // Определяем размеры кадра из первого чанка (VP8X / VP8 / VP8L), чтобы гарантировать валидный заголовок VP8X
    let mut out = Vec::with_capacity(clean_webp.len() + tiff_exif.len() + xmp_utf8.len() + 48);
    out.extend_from_slice(b"RIFF\0\0\0\0WEBP");

    if &clean_webp[12..16] == b"VP8X" && clean_webp.len() >= 30 {
        out.extend_from_slice(&clean_webp[12..]);
        // Включаем биты EXIF (0x08) и XMP (0x04) в байте флагов VP8X
        out[20] |= 0x08 | 0x04;
    } else {
        let (w, h) = image::ImageReader::new(Cursor::new(clean_webp))
            .with_guessed_format()?
            .into_dimensions()?;
        let w_minus_1 = w.saturating_sub(1);
        let h_minus_1 = h.saturating_sub(1);

        out.extend_from_slice(b"VP8X");
        out.extend_from_slice(&10u32.to_le_bytes());
        let flags: u8 = 0x08 | 0x04;
        out.extend_from_slice(&[
            flags,
            0,
            0,
            0,
            (w_minus_1 & 0xFF) as u8,
            ((w_minus_1 >> 8) & 0xFF) as u8,
            ((w_minus_1 >> 16) & 0xFF) as u8,
            (h_minus_1 & 0xFF) as u8,
            ((h_minus_1 >> 8) & 0xFF) as u8,
            ((h_minus_1 >> 16) & 0xFF) as u8,
        ]);
        out.extend_from_slice(&clean_webp[12..]);
    }

    append_riff_chunk(&mut out, b"EXIF", tiff_exif);
    append_riff_chunk(&mut out, b"XMP ", xmp_utf8);

    let riff_size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Ok(out)
}

fn append_riff_chunk(out: &mut Vec<u8>, fourcc: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(fourcc);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    if payload.len() & 1 == 1 {
        out.push(0);
    }
}

// ---------------------------------------------------------------------------
// Построитель компактного стандарта TIFF/EXIF (Little-Endian) + Adobe XMP
// ---------------------------------------------------------------------------

/// Формирует валидный блок TIFF/EXIF (`II\x2A\x00`), полностью читаемый Проводником Windows,
/// nomacs, Lightroom и `kamadak-exif`, включая поддержку русских букв в `ImageDescription` и `UserComment`.
pub fn build_minimal_tiff_exif(fields: &EditableMetadataFields) -> Vec<u8> {
    struct RawIfdEntry {
        tag: u16,
        dtype: u16, // 2 = ASCII, 4 = LONG, 7 = UNDEFINED
        count: u32,
        data: Vec<u8>,
    }

    let mut ifd0: Vec<RawIfdEntry> = Vec::new();
    let mut sub_ifd: Vec<RawIfdEntry> = Vec::new();

    if !fields.description.trim().is_empty() {
        let mut desc_bytes = fields.description.trim().as_bytes().to_vec();
        desc_bytes.push(0);
        ifd0.push(RawIfdEntry {
            tag: 0x010E, // ImageDescription
            dtype: 2,
            count: desc_bytes.len() as u32,
            data: desc_bytes,
        });

        // Дублируем в Exif UserComment (0x9286) с префиксом UTF-8 / UNICODE для программ, игнорирующих UTF-8 в ASCII-тегах
        let mut user_comment = b"UNICODE\0".to_vec();
        for u16_unit in fields.description.trim().encode_utf16() {
            user_comment.extend_from_slice(&u16_unit.to_le_bytes());
        }
        sub_ifd.push(RawIfdEntry {
            tag: 0x9286, // UserComment
            dtype: 7,
            count: user_comment.len() as u32,
            data: user_comment,
        });
    }

    if !fields.author.trim().is_empty() {
        let mut artist = fields.author.trim().as_bytes().to_vec();
        artist.push(0);
        ifd0.push(RawIfdEntry {
            tag: 0x013B, // Artist
            dtype: 2,
            count: artist.len() as u32,
            data: artist,
        });
    }

    if !fields.date_original.trim().is_empty() {
        let mut dt = fields.date_original.trim().as_bytes().to_vec();
        dt.push(0);
        ifd0.push(RawIfdEntry {
            tag: 0x0132, // DateTime
            dtype: 2,
            count: dt.len() as u32,
            data: dt.clone(),
        });
        sub_ifd.push(RawIfdEntry {
            tag: 0x9003, // DateTimeOriginal
            dtype: 2,
            count: dt.len() as u32,
            data: dt,
        });
    }

    let mut sw = b"RefLoupe\0".to_vec();
    if sw.len() < 4 {
        sw.resize(4, 0);
    }
    ifd0.push(RawIfdEntry {
        tag: 0x0131, // Software
        dtype: 2,
        count: 9,
        data: b"RefLoupe\0".to_vec(),
    });

    let has_sub = !sub_ifd.is_empty();
    if has_sub {
        ifd0.push(RawIfdEntry {
            tag: 0x8769, // ExifIFDPointer (заполним смещением ниже)
            dtype: 4,
            count: 1,
            data: vec![0, 0, 0, 0],
        });
    }

    ifd0.sort_by_key(|e| e.tag);
    sub_ifd.sort_by_key(|e| e.tag);

    let mut buf = Vec::with_capacity(256);
    // TIFF Little-Endian header: "II", 42, offset to IFD0 = 8
    buf.extend_from_slice(b"II\x2A\x00\x08\x00\x00\x00");

    let ifd0_start = buf.len(); // 8
    let ifd0_table_bytes = 2 + ifd0.len() * 12 + 4;
    let mut heap_cursor = ifd0_start + ifd0_table_bytes;

    // Считаем размер кучи IFD0, чтобы знать точный адрес начала Exif SubIFD
    let mut ifd0_heap = Vec::new();
    let mut ifd0_offsets = Vec::with_capacity(ifd0.len());
    for entry in &ifd0 {
        if entry.data.len() <= 4 {
            ifd0_offsets.push(None);
        } else {
            let off = heap_cursor + ifd0_heap.len();
            ifd0_offsets.push(Some(off as u32));
            ifd0_heap.extend_from_slice(&entry.data);
            if ifd0_heap.len() & 1 == 1 {
                ifd0_heap.push(0);
            }
        }
    }

    let sub_ifd_offset = (heap_cursor + ifd0_heap.len()) as u32;

    // Записываем таблицу IFD0
    buf.extend_from_slice(&(ifd0.len() as u16).to_le_bytes());
    for (entry, ext_off) in ifd0.iter().zip(ifd0_offsets.into_iter()) {
        buf.extend_from_slice(&entry.tag.to_le_bytes());
        buf.extend_from_slice(&entry.dtype.to_le_bytes());
        buf.extend_from_slice(&entry.count.to_le_bytes());
        if entry.tag == 0x8769 {
            buf.extend_from_slice(&sub_ifd_offset.to_le_bytes());
        } else if let Some(off) = ext_off {
            buf.extend_from_slice(&off.to_le_bytes());
        } else {
            let mut inline = [0u8; 4];
            inline[..entry.data.len()].copy_from_slice(&entry.data);
            buf.extend_from_slice(&inline);
        }
    }
    // Next IFD offset = 0
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&ifd0_heap);

    if has_sub {
        debug_assert_eq!(buf.len() as u32, sub_ifd_offset);
        let sub_table_bytes = 2 + sub_ifd.len() * 12 + 4;
        heap_cursor = buf.len() + sub_table_bytes;
        let mut sub_heap = Vec::new();

        buf.extend_from_slice(&(sub_ifd.len() as u16).to_le_bytes());
        for entry in &sub_ifd {
            buf.extend_from_slice(&entry.tag.to_le_bytes());
            buf.extend_from_slice(&entry.dtype.to_le_bytes());
            buf.extend_from_slice(&entry.count.to_le_bytes());
            if entry.data.len() <= 4 {
                let mut inline = [0u8; 4];
                inline[..entry.data.len()].copy_from_slice(&entry.data);
                buf.extend_from_slice(&inline);
            } else {
                let off = (heap_cursor + sub_heap.len()) as u32;
                buf.extend_from_slice(&off.to_le_bytes());
                sub_heap.extend_from_slice(&entry.data);
                if sub_heap.len() & 1 == 1 {
                    sub_heap.push(0);
                }
            }
        }
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&sub_heap);
    }

    buf
}

fn build_xmp_packet(fields: &EditableMetadataFields) -> String {
    let desc = xml_escape(fields.description.trim());
    let author = xml_escape(fields.author.trim());
    let date = xml_escape(fields.date_original.trim());

    format!(
        concat!(
            r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">"#,
            r#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">"#,
            r#"<rdf:Description rdf:about="" "#,
            r#"xmlns:dc="http://purl.org/dc/elements/1.1/" "#,
            r#"xmlns:xmp="http://ns.adobe.com/xap/1.0/">"#,
            r#"<xmp:CreatorTool>RefLoupe</xmp:CreatorTool>"#,
            r#"<xmp:CreateDate>{date}</xmp:CreateDate>"#,
            r#"<dc:creator><rdf:Seq><rdf:li>{author}</rdf:li></rdf:Seq></dc:creator>"#,
            r#"<dc:description><rdf:Alt><rdf:li xml:lang="x-default">{desc}</rdf:li></rdf:Alt></dc:description>"#,
            r#"</rdf:Description></rdf:RDF></x:xmpmeta>"#
        ),
        date = date,
        author = author,
        desc = desc
    )
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Разбор XMP и IPTC IIM + вспомогательные таблицы имён EXIF
// ---------------------------------------------------------------------------

fn locate_xmp_packet(bytes: &[u8]) -> Option<&[u8]> {
    const START_TAG: &[u8] = b"<x:xmpmeta";
    const END_TAG: &[u8] = b"</x:xmpmeta>";

    let start = bytes
        .windows(START_TAG.len())
        .position(|w| w == START_TAG)?;
    let rel_end = bytes[start..]
        .windows(END_TAG.len())
        .position(|w| w == END_TAG)?;
    Some(&bytes[start..start + rel_end + END_TAG.len()])
}

fn parse_xmp_packet(xmp_bytes: &[u8], report: &mut ImageMetadataReport) {
    let mut reader = XmlReader::from_reader(xmp_bytes);
    reader.config_mut().trim_text(true);

    let mut buf = Vec::new();
    let mut tag_stack: Vec<String> = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                for attr in e.attributes().flatten() {
                    let key = String::from_utf8_lossy(attr.key.as_ref()).into_owned();
                    let val = String::from_utf8_lossy(&attr.value).trim().to_string();
                    record_xmp_pair(&key, &val, report);
                }
                let qname = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                tag_stack.push(qname);
            }
            Ok(XmlEvent::Empty(ref e)) => {
                for attr in e.attributes().flatten() {
                    let key = String::from_utf8_lossy(attr.key.as_ref()).into_owned();
                    let val = String::from_utf8_lossy(&attr.value).trim().to_string();
                    record_xmp_pair(&key, &val, report);
                }
            }
            Ok(XmlEvent::Text(ref t)) => {
                if let Ok(txt) = t.unescape() {
                    let trimmed = txt.trim();
                    if !trimmed.is_empty() {
                        let context_tag = tag_stack
                            .iter()
                            .rev()
                            .find(|name| !matches!(name.as_str(), "rdf:li" | "rdf:Seq" | "rdf:Alt" | "rdf:Bag"))
                            .cloned()
                            .unwrap_or_default();
                        record_xmp_pair(&context_tag, trimmed, report);
                    }
                }
            }
            Ok(XmlEvent::End(_)) => {
                tag_stack.pop();
            }
            Ok(XmlEvent::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

fn record_xmp_pair(raw_key: &str, val: &str, report: &mut ImageMetadataReport) {
    if val.is_empty() {
        return;
    }
    let label_opt = match raw_key {
        "dc:description" | "tiff:ImageDescription" => {
            if report.editable.description.is_empty() {
                report.editable.description = val.to_string();
            }
            Some("Описание (XMP)")
        }
        "dc:creator" | "tiff:Artist" => {
            if report.editable.author.is_empty() {
                report.editable.author = val.to_string();
            }
            Some("Автор (XMP)")
        }
        "xmp:CreateDate" | "exif:DateTimeOriginal" => {
            if report.editable.date_original.is_empty() {
                report.editable.date_original = val.to_string();
            }
            Some("Дата создания (XMP)")
        }
        "dc:title" => Some("Заголовок (XMP)"),
        "dc:subject" => Some("Тег / Ключевое слово"),
        "dc:rights" => Some("Права (XMP)"),
        "xmp:CreatorTool" => Some("Программа (XMP)"),
        "xmp:Rating" => Some("Рейтинг (XMP)"),
        _ => None,
    };

    if let Some(label) = label_opt {
        report.xmp_count += 1;
        report.rows.push(MetadataTagRow {
            family: "XMP",
            key_ru: label.to_string(),
            value: truncate_tag_val(val, 140),
        });
    }
}

fn parse_jpeg_iptc_app13(bytes: &[u8], report: &mut ImageMetadataReport) {
    if bytes.len() < 16 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return;
    }
    let mut pos = 2usize;
    while pos + 4 <= bytes.len() && bytes[pos] == 0xFF {
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            break;
        }
        if marker == 0xED {
            let seg = &bytes[pos + 2..pos + seg_len];
            scan_iptc_datasets(seg, report);
        }
        pos += seg_len;
    }
}

fn scan_iptc_datasets(app13: &[u8], report: &mut ImageMetadataReport) {
    // Ищем маркеры записи IPTC IIM: `0x1C 0x02 <dataset> <len_hi> <len_lo>`
    let mut i = 0usize;
    while i + 5 <= app13.len() {
        if app13[i] == 0x1C && app13[i + 1] == 0x02 {
            let ds = app13[i + 2];
            let len = u16::from_be_bytes([app13[i + 3], app13[i + 4]]) as usize;
            if len > 0 && len <= 2048 && i + 5 + len <= app13.len() {
                let val = String::from_utf8_lossy(&app13[i + 5..i + 5 + len])
                    .trim()
                    .to_string();
                let label = match ds {
                    5 => Some("Название объекта"),
                    25 => Some("Ключевое слово"),
                    55 => Some("Дата съёмки (IPTC)"),
                    80 => {
                        if report.editable.author.is_empty() {
                            report.editable.author = val.clone();
                        }
                        Some("Автор (IPTC)")
                    }
                    90 => Some("Город"),
                    101 => Some("Страна"),
                    116 => Some("Копирайт (IPTC)"),
                    120 => {
                        if report.editable.description.is_empty() {
                            report.editable.description = val.clone();
                        }
                        Some("Описание (IPTC)")
                    }
                    _ => None,
                };
                if let Some(key_ru) = label {
                    if !val.is_empty() {
                        report.iptc_count += 1;
                        report.rows.push(MetadataTagRow {
                            family: "IPTC",
                            key_ru: key_ru.to_string(),
                            value: truncate_tag_val(&val, 140),
                        });
                    }
                }
                i += 5 + len;
                continue;
            }
        }
        i += 1;
    }
}

fn extract_raw_ascii_or_utf8(field: &exif::Field, fallback: &str) -> String {
    if let exif::Value::Ascii(ref vecs) = field.value {
        if let Some(first) = vecs.first() {
            let trimmed: &[u8] = first
                .split(|&b| b == 0)
                .next()
                .unwrap_or(first.as_slice());
            if let Ok(utf8) = std::str::from_utf8(trimmed) {
                let s = utf8.trim();
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    fallback.trim_matches('"').trim().to_string()
}

fn extract_user_comment_utf8(field: &exif::Field) -> Option<String> {
    let raw = match field.value {
        exif::Value::Undefined(ref b, _) => b.as_slice(),
        _ => return None,
    };
    if raw.len() > 8 && &raw[..8] == b"UNICODE\0" {
        let payload = &raw[8..];
        let mut units = Vec::with_capacity(payload.len() / 2);
        for pair in payload.chunks_exact(2) {
            let u = u16::from_le_bytes([pair[0], pair[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        return String::from_utf16(&units).ok();
    }
    if raw.len() > 8 && &raw[..8] == b"ASCII\0\0\0" {
        return Some(String::from_utf8_lossy(&raw[8..]).trim_matches('\0').trim().to_string());
    }
    None
}

fn clean_exif_display_string(raw: &str) -> String {
    raw.trim().trim_matches('"').trim().to_string()
}

fn truncate_tag_val(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars).collect();
        format!("{}…", head)
    }
}

fn human_exif_tag_name(tag: Tag) -> Option<&'static str> {
    match tag {
        Tag::Make => Some("Производитель камеры"),
        Tag::Model => Some("Модель камеры"),
        Tag::LensModel => Some("Объектив"),
        Tag::DateTimeOriginal => Some("Дата съёмки"),
        Tag::DateTime => Some("Дата файла (EXIF)"),
        Tag::ExposureTime => Some("Выдержка"),
        Tag::FNumber => Some("Диафрагма"),
        Tag::PhotographicSensitivity => Some("ISO"),
        Tag::FocalLength => Some("Фокусное расстояние"),
        Tag::ExposureBiasValue => Some("Экспокоррекция"),
        Tag::Flash => Some("Вспышка"),
        Tag::WhiteBalance => Some("Баланс белого"),
        Tag::ColorSpace => Some("Цветовое пространство"),
        Tag::Orientation => Some("Ориентация"),
        Tag::Software => Some("Программа"),
        Tag::Artist => Some("Автор"),
        Tag::Copyright => Some("Копирайт"),
        Tag::ImageDescription => Some("Описание / Заметка"),
        Tag::UserComment => Some("Комментарий"),
        Tag::GPSLatitude => Some("GPS Широта"),
        Tag::GPSLongitude => Some("GPS Долгота"),
        Tag::GPSAltitude => Some("GPS Высота"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder};

    #[test]
    fn test_jpeg_lossless_write_inspect_and_strip_metadata_roundtrip() {
        let rgba = vec![180u8; 16 * 16 * 4];
        let mut rgb = Vec::with_capacity(16 * 16 * 3);
        for px in rgba.chunks_exact(4) {
            rgb.extend_from_slice(&px[..3]);
        }
        let mut jpeg_bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg_bytes, 90)
            .write_image(&rgb, 16, 16, ColorType::Rgb8.into())
            .unwrap();

        let fields = EditableMetadataFields {
            description: "Референс освещения сцены".to_string(),
            author: "RefLoupe Artist".to_string(),
            date_original: "2026:12:31 19:30:00".to_string(),
        };

        let with_meta = write_editable_metadata_lossless("jpg", &jpeg_bytes, &fields)
            .unwrap()
            .unwrap();

        let report = inspect_metadata_bytes(&with_meta);
        assert!(report.exif_count >= 3);
        assert!(report.xmp_count >= 2);
        assert_eq!(report.editable.description, "Референс освещения сцены");
        assert_eq!(report.editable.author, "RefLoupe Artist");
        assert_eq!(report.editable.date_original, "2026:12:31 19:30:00");

        let stripped = strip_all_metadata_lossless("jpg", &with_meta)
            .unwrap()
            .unwrap();
        let clean_report = inspect_metadata_bytes(&stripped);
        assert_eq!(clean_report.total_tags(), 0);

        // Проверяем, что пиксели JPEG по-прежнему валидны и декодируются без ошибок
        let decoded = image::load_from_memory(&stripped).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (16, 16));
    }

    #[test]
    fn test_png_lossless_exif_and_xmp_roundtrip() {
        let rgba = vec![220u8; 12 * 12 * 4];
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(&rgba, 12, 12, ColorType::Rgba8.into())
            .unwrap();

        let fields = EditableMetadataFields {
            description: "PNG Note".to_string(),
            author: "Studio".to_string(),
            date_original: "2026:12:31 12:00:00".to_string(),
        };

        let updated = write_editable_metadata_lossless("png", &png_bytes, &fields)
            .unwrap()
            .unwrap();
        let report = inspect_metadata_bytes(&updated);
        assert_eq!(report.editable.author, "Studio");

        let clean = strip_all_metadata_lossless("png", &updated).unwrap().unwrap();
        assert_eq!(inspect_metadata_bytes(&clean).total_tags(), 0);
    }
}
