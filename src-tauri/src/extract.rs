// ============================================================================
// Juridix — Assistant IA juridique desktop
// ============================================================================
// Auteur  : Pierre COUGET
// Licence : GNU Affero General Public License v3.0 (AGPL-3.0)
//           https://www.gnu.org/licenses/agpl-3.0.html
// Année   : 2026
// ----------------------------------------------------------------------------
// Ce fichier fait partie du projet Juridix.
// Vous pouvez le redistribuer et/ou le modifier selon les termes de la
// licence AGPL-3.0 publiée par la Free Software Foundation.
// ============================================================================

use anyhow::{bail, Result};
use std::time::Duration;

const MAX_CHARS: usize = 500_000;

/// Durée maximale d'une extraction (au-delà, le fichier est abandonné).
const EXTRACT_TIMEOUT: Duration = Duration::from_secs(120);

/// Extraction hors du runtime asynchrone : l'analyse d'un PDF est de la charge CPU qui, lancée
/// directement dans un gestionnaire `async`, bloquerait un thread de travail de tokio. Un fichier
/// malformé qui panique ou ne termine pas se traduit par une erreur, pas par un blocage.
/// NB : le délai libère la requête ; le thread d'analyse, lui, ne peut pas être interrompu et
/// finit son travail en arrière-plan.
pub async fn extract_text_async(content: Vec<u8>, ext: String) -> Result<String> {
    let job = tokio::task::spawn_blocking(move || extract_text(&content, &ext));
    match tokio::time::timeout(EXTRACT_TIMEOUT, job).await {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => bail!("Extraction interrompue : {e}"),
        Err(_) => bail!(
            "Extraction trop longue (plus de {} s) : fichier abandonné.",
            EXTRACT_TIMEOUT.as_secs()
        ),
    }
}

/// Coupe `s` à `max` octets au plus, sur une frontière de caractère. (`&s[..max]` panique si
/// `max` tombe au milieu d'un caractère multi-octets, ce qui arrive vite avec des accents.)
fn truncate_on_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn extract_text(content: &[u8], ext: &str) -> Result<String> {
    let text = match ext {
        "pdf" => extract_pdf(content)?,
        "docx" | "doc" => extract_docx(content)?,
        "txt" | "md" | "markdown" | "rst" | "csv" => {
            // Texte brut — UTF-8 avec fallback latin-1
            match std::str::from_utf8(content) {
                Ok(s) => s.to_string(),
                Err(_) => content.iter().map(|&b| b as char).collect(),
            }
        }
        other => bail!(
            "Format non supporté : .{other}. Formats acceptés : pdf, docx, doc, txt, md, csv."
        ),
    };

    if text.trim().is_empty() {
        bail!("Le fichier ne contient pas de texte extractible.");
    }

    if text.len() > MAX_CHARS {
        Ok(format!(
            "{}\n\n[... tronqué à {} caractères ...]",
            truncate_on_char_boundary(&text, MAX_CHARS),
            MAX_CHARS
        ))
    } else {
        Ok(text)
    }
}

// ── PDF extraction ────────────────────────────────────────────────────────────

fn extract_pdf(content: &[u8]) -> Result<String> {
    // Refuse d'emblée un fichier qui n'est pas un PDF (la signature %PDF- doit figurer dans le
    // premier kilo-octet, comme le tolère la spécification).
    let head = &content[..content.len().min(1024)];
    if !head.windows(5).any(|w| w == b"%PDF-") {
        bail!("Ce fichier n'est pas un PDF valide (signature %PDF- absente).");
    }
    // pdf-extract gère les encodages CID, ToUnicode, Type1, TrueType, etc. Il peut paniquer sur un
    // PDF malformé : on convertit la panique en erreur.
    let parsed = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(content));
    match parsed {
        Ok(Ok(text)) if !text.trim().is_empty() => Ok(text),
        Ok(Ok(_)) => {
            bail!(
                "Le PDF ne contient pas de texte extractible (PDF scanné ou image). \
                 Utilisez un outil d'OCR avant l'ingestion."
            )
        }
        Ok(Err(e)) => {
            bail!("Extraction PDF échouée : {}", e)
        }
        Err(_) => bail!("Le PDF est malformé : extraction impossible."),
    }
}

// ── DOCX extraction ───────────────────────────────────────────────────────────

fn extract_docx(content: &[u8]) -> Result<String> {
    use std::io::Cursor;
    use zip::ZipArchive;

    let cursor = Cursor::new(content);
    let mut archive = ZipArchive::new(cursor)?;

    // word/document.xml contains the main body text
    let xml = {
        let mut file = match archive.by_name("word/document.xml") {
            Ok(f) => f,
            Err(_) => bail!("word/document.xml introuvable dans le DOCX"),
        };
        use std::io::Read;
        // Borne la taille décompressée (protection contre les « bombes ZIP »).
        const MAX_DOCX_XML_BYTES: u64 = 64 * 1024 * 1024;
        if file.size() > MAX_DOCX_XML_BYTES {
            bail!("document.xml trop volumineux une fois décompressé");
        }
        let mut raw = Vec::new();
        file.by_ref()
            .take(MAX_DOCX_XML_BYTES + 1)
            .read_to_end(&mut raw)?;
        if raw.len() as u64 > MAX_DOCX_XML_BYTES {
            bail!("document.xml trop volumineux une fois décompressé");
        }
        String::from_utf8(raw)?
    };

    Ok(docx_xml_to_text(&xml))
}

fn docx_xml_to_text(xml: &str) -> String {
    // Extract text runs from XML, preserving paragraph breaks
    let mut text = String::new();
    let mut in_w_t = false;
    let mut after_para = false;

    let bytes = xml.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Find end of tag
            let tag_start = i + 1;
            let tag_end = match bytes[tag_start..].iter().position(|&b| b == b'>') {
                Some(p) => tag_start + p,
                None => break,
            };
            let tag = &xml[tag_start..tag_end];

            if tag.starts_with("w:t")
                && (tag.len() == 3
                    || tag.as_bytes().get(3) == Some(&b' ')
                    || tag.as_bytes().get(3) == Some(&b'/'))
            {
                in_w_t = !tag.ends_with('/');
                after_para = false;
            } else if tag.starts_with("/w:t") {
                in_w_t = false;
            } else if tag.starts_with("w:p")
                && (tag.len() == 3
                    || tag.as_bytes().get(3) == Some(&b' ')
                    || tag.as_bytes().get(3) == Some(&b'/')
                    || tag.as_bytes().get(3) == Some(&b'>'))
                && !text.is_empty()
                && !after_para
            {
                text.push('\n');
                after_para = true;
            }

            i = tag_end + 1;
        } else {
            if in_w_t {
                // Decode XML entities inline
                let ch = bytes[i] as char;
                text.push(ch);
                after_para = false;
            }
            i += 1;
        }
    }

    // Clean up XML entities
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_troncature_ne_coupe_jamais_un_caractere() {
        // « é » fait 2 octets : l'octet 500 000 est ici au milieu d'un caractère
        // (l'ancien `&text[..MAX_CHARS]` paniquait).
        let text = format!("a{}", "é".repeat(300_000));
        assert!(!text.is_char_boundary(MAX_CHARS));
        let cut = truncate_on_char_boundary(&text, MAX_CHARS);
        assert_eq!(cut.len(), MAX_CHARS - 1);
        assert!(cut.ends_with('é'));
        let out = extract_text(text.as_bytes(), "txt").unwrap();
        assert!(out.contains("[... tronqué à 500000 caractères ...]"));
    }

    #[test]
    fn texte_court_inchange() {
        assert_eq!(truncate_on_char_boundary("abc", 10), "abc");
        assert_eq!(truncate_on_char_boundary("abc", 3), "abc");
        assert_eq!(truncate_on_char_boundary("aéb", 2), "a");
    }

    #[test]
    fn un_faux_pdf_est_refuse_sans_paniquer() {
        let err = extract_text(b"ceci n'est pas un pdf", "pdf").unwrap_err();
        assert!(err.to_string().contains("pas un PDF valide"));
    }

    #[test]
    fn un_pdf_tronque_donne_une_erreur_pas_une_panique() {
        let err = extract_text(b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog", "pdf");
        assert!(err.is_err());
    }

    #[test]
    fn format_inconnu_refuse() {
        assert!(extract_text(b"x", "exe").is_err());
    }

    #[tokio::test]
    async fn extraction_asynchrone() {
        let ok = extract_text_async(b"bonjour".to_vec(), "txt".into())
            .await
            .unwrap();
        assert_eq!(ok, "bonjour");
        assert!(extract_text_async(b"pas un pdf".to_vec(), "pdf".into())
            .await
            .is_err());
    }
}
