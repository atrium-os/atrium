//! OMML (`.docx`), ODF MathML (`.odt`), and native `.owrite` equation round trips
//! plus hostile-input bounds tests.

use std::sync::Arc;

use officina_convert::math::{read_mathml, read_omml};
use officina_convert::zip::ZipWriter;
use officina_convert::{docx, odt, xml};
use officina_text::math::{EqParseError, Equation, MAX_EQUATION_DEPTH, MAX_MATRIX_COLS};
use officina_text::model::{Align, CharAttrs, Para, TextDoc, OBJECT_CHAR};
use officina_text::native;

fn equations_in(d: &TextDoc) -> Vec<Arc<Equation>> {
    let mut out = Vec::new();
    for b in 0..d.blocks.len() {
        let Some(p) = d.para(b) else { continue };
        for (s, e, aid) in p.spans() {
            if let Some(eq) = &d.attrs.get(aid).equation {
                let count = p.text[s as usize..e as usize].matches(OBJECT_CHAR).count();
                for _ in 0..count {
                    out.push(eq.clone());
                }
            }
        }
    }
    out
}

#[test]
fn docx_and_odt_and_native_round_trip_all_equation_constructs() {
    let exprs = [
        ("x = (-b ± √(b^2-4ac))/(2a)", true),
        ("∑_{i=1}^n i^2 = n(n+1)(2n+1)/6", true),
        ("∫_0^∞ e^(-x^2) dx = √π/2", false),
        ("∏_{k=1}^n a_k", false),
        ("root(3, x + y)", false),
        ("lim_{x → 0} sin(x)/x = 1", true),
        ("hat(x) + bar(y) + vec(v) + tilde(z) + dot(q)", false),
        ("[1, 0; 0, 1]", true),
        ("x_i^2 + y_j", false),
    ];

    let mut d = TextDoc::new();
    d.blocks.remove(0);
    for (i, (src, display)) in exprs.iter().enumerate() {
        let eq = Arc::new(Equation::parse_linear_with(src, *display).unwrap());
        let a = d.attrs.intern(CharAttrs { equation: Some(eq), ..Default::default() });
        if *display {
            let mut p = Para::new(d.new_id(), &OBJECT_CHAR.to_string(), 0);
            p.runs = vec![(0, a)];
            p.props.align = Some(Align::Center);
            d.blocks.insert(d.blocks.len(), officina_text::model::Block::Para(p));
        } else {
            let text = format!("Inline {i}: {OBJECT_CHAR} end.");
            let s = format!("Inline {i}: ").len() as u32;
            let e = s + OBJECT_CHAR.len_utf8() as u32;
            d.push_para(&text, 0, vec![(0, 0), (s, a), (e, 0)]);
        }
    }

    // Native round trip.
    let mut nat = Vec::new();
    native::save(&d, &[], &mut nat).unwrap();
    let d_nat = native::load(&nat[..]).unwrap().doc;
    let nat_eqs = equations_in(&d_nat);
    assert_eq!(nat_eqs.len(), exprs.len());
    for (a, b) in equations_in(&d).iter().zip(&nat_eqs) {
        assert_eq!(a, b);
    }

    // DOCX OMML round trip.
    let docx_bytes = docx::write(&d, Vec::new()).unwrap();
    let (d_docx, rep_docx) = docx::read(&docx_bytes).unwrap();
    assert!(!rep_docx.report.lines().iter().any(|l| l.contains("equation")), "{:?}", rep_docx.report.lines());
    let docx_eqs = equations_in(&d_docx);
    assert_eq!(docx_eqs.len(), exprs.len());
    for (orig, back) in equations_in(&d).iter().zip(&docx_eqs) {
        assert_eq!(orig.display, back.display);
        assert_eq!(orig.to_linear(), back.to_linear(), "DOCX linear mismatch");
    }

    // ODT MathML (`Object N/content.xml`) round trip.
    let odt_bytes = odt::write(&d, Vec::new()).unwrap();
    let (d_odt, rep_odt) = odt::read(&odt_bytes).unwrap();
    assert!(!rep_odt.report.lines().iter().any(|l| l.contains("equation")), "{:?}", rep_odt.report.lines());
    let odt_eqs = equations_in(&d_odt);
    assert_eq!(odt_eqs.len(), exprs.len());
    for (orig, back) in equations_in(&d).iter().zip(&odt_eqs) {
        assert_eq!(orig.display, back.display);
        let ol = orig.to_linear();
        let bl = back.to_linear();
        assert_eq!(
            Equation::parse_linear_with(&ol, orig.display).unwrap_or_else(|e| panic!("orig {ol:?}: {e}")),
            Equation::parse_linear_with(&bl, back.display).unwrap_or_else(|e| panic!("back {bl:?} (from {ol:?}): {e}")),
            "ODT linear mismatch: {} vs {}",
            ol,
            bl
        );
    }
}

#[test]
fn odt_reads_inline_mathml_and_libreoffice_object_with_replacement_image() {
    // Build a minimal ODT containing BOTH:
    // 1) Object 1/content.xml with <semantics> + <annotation> AND a fallback <draw:image> in the same frame
    // 2) inline <math:math> directly inside <draw:object>
    let mut z = ZipWriter::new(Vec::new());
    z.add_stored("mimetype", b"application/vnd.oasis.opendocument.text").unwrap();
    z.add(
        "META-INF/manifest.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.text"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/><manifest:file-entry manifest:full-path="Object 1/content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#,
    ).unwrap();
    z.add(
        "styles.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?><office:document-styles xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"><office:styles/><office:automatic-styles/><office:master-styles><style:master-page style:name="Standard"/></office:master-styles></office:document-styles>"#,
    ).unwrap();
    z.add(
        "Object 1/content.xml",
        br#"<?xml version="1.0" encoding="UTF-8"?><math xmlns="http://www.w3.org/1998/Math/MathML" display="block"><semantics><mrow><mi>E</mi><mo>=</mo><mi>m</mi><msup><mi>c</mi><mn>2</mn></msup></mrow><annotation encoding="StarMath 5.0">E = m c^2</annotation></semantics></math>"#,
    ).unwrap();
    z.add_stored("ObjectReplacements/Object 1", b"SVM-PLACEHOLDER").unwrap();
    z.add(
        "content.xml",
        r#"<?xml version="1.0" encoding="UTF-8"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:math="http://www.w3.org/1998/Math/MathML"><office:body><office:text><text:p><draw:frame draw:name="Object1" text:anchor-type="as-char"><draw:object xlink:href="./Object 1"/><draw:image xlink:href="./ObjectReplacements/Object 1"/></draw:frame></text:p><text:p>Area <draw:frame draw:name="InlineMath" text:anchor-type="as-char"><draw:object><math:math display="inline"><math:mi>π</math:mi><math:msup><math:mi>r</math:mi><math:mn>2</math:mn></math:msup></math:math></draw:object></draw:frame></text:p></office:text></office:body></office:document-content>"#.as_bytes(),
    ).unwrap();
    let bytes = z.finish().unwrap();

    let (doc, rep) = odt::read(&bytes).unwrap();
    let eqs = equations_in(&doc);
    assert_eq!(eqs.len(), 2, "notes: {:?}", rep.report.lines());
    assert!(eqs[0].display);
    assert_eq!(eqs[0].to_linear(), "E = mc^2");
    assert!(!eqs[1].display);
    assert_eq!(eqs[1].to_linear(), "πr^2");
}

#[test]
fn hostile_deeply_nested_omml_and_mathml_are_rejected() {
    // >64 deep OMML fraction
    let mut omml = String::from(r#"<m:oMath xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math">"#);
    for _ in 0..=(MAX_EQUATION_DEPTH + 4) {
        omml.push_str("<m:f><m:num><m:r><m:t>1</m:t></m:r></m:num><m:den>");
    }
    omml.push_str("<m:r><m:t>2</m:t></m:r>");
    for _ in 0..=(MAX_EQUATION_DEPTH + 4) {
        omml.push_str("</m:den></m:f>");
    }
    omml.push_str("</m:oMath>");
    let el = xml::parse(omml.as_bytes()).unwrap();
    assert_eq!(read_omml(&el, false), Err(EqParseError::TooDeep));

    // >64 deep MathML mrow/mfrac
    let mut mml = String::from(r#"<math xmlns="http://www.w3.org/1998/Math/MathML">"#);
    for _ in 0..=(MAX_EQUATION_DEPTH + 4) {
        mml.push_str("<mfrac><mn>1</mn>");
    }
    mml.push_str("<mn>2</mn>");
    for _ in 0..=(MAX_EQUATION_DEPTH + 4) {
        mml.push_str("</mfrac>");
    }
    mml.push_str("</math>");
    let mel = xml::parse(mml.as_bytes()).unwrap();
    assert_eq!(read_mathml(&mel, None), Err(EqParseError::TooDeep));

    // Oversized matrix in MathML
    let mut mat = String::from(r#"<math xmlns="http://www.w3.org/1998/Math/MathML"><mtable><mtr>"#);
    for _ in 0..=(MAX_MATRIX_COLS + 2) {
        mat.push_str("<mtd><mn>1</mn></mtd>");
    }
    mat.push_str("</mtr></mtable></math>");
    let mat_el = xml::parse(mat.as_bytes()).unwrap();
    assert_eq!(read_mathml(&mat_el, None), Err(EqParseError::MatrixTooLarge));
}
