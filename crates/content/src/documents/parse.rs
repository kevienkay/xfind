use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;

use super::{Block, Format, Outcome, Parsed, MAX_INPUT, MAX_TEXT};

const MAX_XML: usize = 8 << 20;
const MAX_BLOCKS: usize = 10_000;
const MAX_PAGES: usize = 1_000;
const WORD_NS: &[u8] = b"http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const STRICT_WORD_NS: &[u8] = b"http://purl.oclc.org/ooxml/wordprocessingml/main";

pub fn extract(path: &Path) -> Parsed {
    let Some(format) = Format::of(path) else {
        return Parsed::skipped(Outcome::Unsupported);
    };
    let Ok(file) = File::open(path) else {
        return Parsed::skipped(Outcome::Unreadable);
    };
    let mut bytes = Vec::new();
    if file.take(MAX_INPUT + 1).read_to_end(&mut bytes).is_err() {
        return Parsed::skipped(Outcome::Unreadable);
    }
    if bytes.len() as u64 > MAX_INPUT {
        return Parsed::skipped(Outcome::TooLarge);
    }
    let result = match format {
        Format::Pdf => pdf(bytes),
        Format::Docx => docx(bytes),
    };
    result.unwrap_or_else(Parsed::skipped)
}

fn docx(bytes: Vec<u8>) -> Result<Parsed, Outcome> {
    if bytes.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1") {
        return Err(Outcome::Protected);
    }
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|_| Outcome::Invalid)?;
    let entry = zip.by_name("word/document.xml").map_err(|error| {
        if matches!(
            error,
            zip::result::ZipError::UnsupportedArchive(zip::result::ZipError::PASSWORD_REQUIRED)
        ) {
            Outcome::Protected
        } else {
            Outcome::Invalid
        }
    })?;
    if entry.size() > MAX_XML as u64 {
        return Err(Outcome::TooLarge);
    }
    let mut xml = Vec::new();
    entry
        .take(MAX_XML as u64 + 1)
        .read_to_end(&mut xml)
        .map_err(|_| Outcome::Invalid)?;
    if xml.len() > MAX_XML {
        return Err(Outcome::TooLarge);
    }

    let mut reader = NsReader::from_reader(xml.as_slice());
    let mut text = String::new();
    let mut blocks = Vec::new();
    let mut bytes = 0;
    let mut position = 0u32;
    let mut in_body = false;
    let mut in_paragraph = false;
    let mut in_text = false;
    loop {
        let (namespace, event) = reader.read_resolved_event().map_err(|_| Outcome::Invalid)?;
        let in_word = matches!(namespace, ResolveResult::Bound(ns) if ns.0 == WORD_NS || ns.0 == STRICT_WORD_NS);
        match event {
            Event::Start(tag) if in_word => match tag.local_name().as_ref() {
                b"body" => in_body = true,
                b"p" if in_body => {
                    in_paragraph = true;
                    position += 1;
                }
                b"t" if in_paragraph => in_text = true,
                _ => {}
            },
            Event::Empty(tag) if in_word && in_paragraph => {
                if matches!(tag.local_name().as_ref(), b"tab" | b"br" | b"cr") {
                    text.push(' ');
                }
            }
            Event::End(tag) if in_word => match tag.local_name().as_ref() {
                b"body" => in_body = false,
                b"t" => in_text = false,
                b"p" => {
                    in_paragraph = false;
                    if push_block(&mut blocks, &mut bytes, position, &text) {
                        return Ok(Parsed::new(blocks, true));
                    }
                    text.clear();
                }
                _ => {}
            },
            Event::Text(value) if in_text => {
                text.push_str(&value.xml10_content().map_err(|_| Outcome::Invalid)?);
            }
            Event::CData(value) if in_text => {
                text.push_str(&value.decode().map_err(|_| Outcome::Invalid)?);
            }
            Event::GeneralRef(reference) if in_text => {
                if let Some(ch) = reference.resolve_char_ref().map_err(|_| Outcome::Invalid)? {
                    text.push(ch);
                } else {
                    let reference = reference.decode().map_err(|_| Outcome::Invalid)?;
                    text.push_str(
                        quick_xml::escape::resolve_xml_entity(&reference)
                            .ok_or(Outcome::Invalid)?,
                    );
                }
            }
            Event::DocType(_) => return Err(Outcome::Invalid),
            Event::Eof if in_body || in_paragraph || in_text => return Err(Outcome::Invalid),
            Event::Eof => break,
            _ => {}
        }
        if bytes + text.len() > MAX_TEXT {
            push_block(&mut blocks, &mut bytes, position, &text);
            return Ok(Parsed::new(blocks, true));
        }
    }
    Ok(Parsed::new(blocks, false))
}

fn push_block(blocks: &mut Vec<Block>, bytes: &mut usize, position: u32, text: &str) -> bool {
    let text = text.trim();
    let available = MAX_TEXT - *bytes;
    let mut end = available.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end != 0 {
        *bytes += end;
        blocks.push(Block {
            position,
            text: text[..end].to_owned(),
        });
    }
    end < text.len() || blocks.len() >= MAX_BLOCKS
}

#[cfg(all(target_os = "macos", not(feature = "portable-pdf")))]
fn pdf(bytes: Vec<u8>) -> Result<Parsed, Outcome> {
    use objc2::msg_send;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::{NSData, NSString};

    // Only the parser process needs PDFKit. Loading lazily also lets
    // searches run on systems where the framework is unavailable.
    let framework = unsafe {
        libc::dlopen(
            c"/System/Library/Frameworks/PDFKit.framework/PDFKit".as_ptr(),
            libc::RTLD_LOCAL | libc::RTLD_NOW,
        )
    };
    if framework.is_null() {
        return Err(Outcome::Unsupported);
    }
    let class = AnyClass::get(c"PDFDocument").ok_or(Outcome::Unsupported)?;

    autoreleasepool(|_| {
        let data = NSData::with_bytes(&bytes);
        // These selectors use the same types as the
        // Objective-C headers, including NSUInteger for the page index.
        let document: Option<Retained<AnyObject>> = unsafe {
            let allocated = msg_send![class, alloc];
            msg_send![allocated, initWithData: &*data]
        };
        let document = document.ok_or(Outcome::Invalid)?;
        let encrypted: Bool = unsafe { msg_send![&*document, isEncrypted] };
        if encrypted.as_bool() {
            return Err(Outcome::Protected);
        }
        let count: usize = unsafe { msg_send![&*document, pageCount] };
        if count == 0 {
            return Err(Outcome::Invalid);
        }
        let mut blocks = Vec::new();
        let mut bytes = 0;
        for i in 0..count.min(MAX_PAGES) {
            let truncated = autoreleasepool(|_| {
                let page: Option<Retained<AnyObject>> =
                    unsafe { msg_send![&*document, pageAtIndex: i] };
                let Some(page) = page else { return false };
                let text: Option<Retained<NSString>> = unsafe { msg_send![&*page, string] };
                text.is_some_and(|text| {
                    push_block(&mut blocks, &mut bytes, i as u32 + 1, &text.to_string())
                })
            });
            if truncated {
                return Ok(Parsed::new(blocks, true));
            }
        }
        Ok(Parsed::new(blocks, count > MAX_PAGES))
    })
}

#[cfg(any(not(target_os = "macos"), feature = "portable-pdf"))]
fn pdf(bytes: Vec<u8>) -> Result<Parsed, Outcome> {
    use pdf_extract::{output_doc_page, Document, PlainTextOutput};
    // The caller isolates this reader in the same time-limited child as DOCX.
    let doc = Document::load_mem(&bytes).map_err(|_| Outcome::Invalid)?;
    if doc.is_encrypted() {
        return Err(Outcome::Protected);
    }
    let pages = doc.get_pages();
    if pages.is_empty() {
        return Err(Outcome::Invalid);
    }
    let mut blocks = Vec::new();
    let mut used = 0;
    for &page in pages.keys().take(MAX_PAGES) {
        let mut text = String::new();
        output_doc_page(&doc, &mut PlainTextOutput::new(&mut text), page)
            .map_err(|_| Outcome::Invalid)?;
        if push_block(&mut blocks, &mut used, page, &text) {
            return Ok(Parsed::new(blocks, true));
        }
    }
    Ok(Parsed::new(blocks, pages.len() > MAX_PAGES))
}
