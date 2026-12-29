//! Workbooks with names in every place that can hold one. Most of these names are in no column, so
//! that nothing but the place itself can give them away.

mod common;

use std::collections::BTreeMap;
use std::io::{Cursor, Read as _, Write as _};

use common::{holds, printed, Desk, KEY};
use dingo_mask::{names, Key, KeySource, Rules, Vault};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

type Parts = BTreeMap<String, String>;

const RULES: &str = r#"
[[file]]
match = "*.xlsx"
sheet = "Satış"
[file.columns]
"Müşteri" = "company"
"Yetkili" = "person"
"Tutar" = "multiply"
"Maaş" = "code"
"Adet" = "keep"
"Not" = "text"
"#;

const HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n";
const MAIN: &str = "xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
    xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn relations(list: &[(&str, &str, &str)]) -> String {
    let list = list.iter().map(|(id, kind, target)| {
        let outside = if target.contains(':') {
            " TargetMode=\"External\""
        } else {
            ""
        };
        format!("<Relationship Id=\"{id}\" Type=\"{REL}/{kind}\" Target=\"{target}\"{outside}/>")
    });
    format!(
        "{HEAD}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
         {}</Relationships>",
        list.collect::<String>()
    )
}

/// Shared strings: 0-6 headings, then values.
const STRINGS: [&str; 14] = [
    "<t>Müşteri</t>",
    "<t>Yetkili</t>",
    "<t>Tutar</t>",
    "<t>Maaş</t>",
    "<t>Adet</t>",
    "<t>Not</t>",
    "<t>Hale Tunç</t>",
    "<t>Örnek Gıda &amp; Tarım A.Ş.</t>",
    "<r><rPr><b/></rPr><t xml:space=\"preserve\">Ayşe </t></r><r><t>Yılmaz</t></r>",
    "<t>İpek Işık</t>",
    "<r><t xml:space=\"preserve\">Ayşe Yıl</t></r><r><rPr><i/></rPr><t>maz'ın siparişi, 0532 123 45 67</t></r>",
    "<t>Kaan Uslu</t>",
    // No cell uses this one any more.
    "<t>Silinmiş Selim</t>",
    "<t>Evet</t>",
];

fn workbook() -> Parts {
    let mut parts = Parts::new();
    let mut add = |name: &str, text: String| drop(parts.insert(name.to_owned(), text));
    add(
        "[Content_Types].xml",
        format!(
            "{HEAD}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
             <Default Extension=\"xml\" ContentType=\"application/xml\"/></Types>"
        ),
    );
    add(
        "_rels/.rels",
        relations(&[
            ("rId1", "officeDocument", "xl/workbook.xml"),
            ("rId2", "thumbnail", "docProps/thumbnail.jpeg"),
        ]),
    );
    add("docProps/thumbnail.jpeg", "Resimdeki Rana".into());
    add(
        "docProps/core.xml",
        format!(
            "{HEAD}<cp:coreProperties xmlns:cp=\"cp\" xmlns:dc=\"dc\" xmlns:dcterms=\"dt\">\
             <dc:title>Başlık Berna</dc:title><dc:creator>Yazar Yavuz</dc:creator>\
             <cp:keywords>Anahtar Asuman</cp:keywords><dc:description>Açıklama Adnan</dc:description>\
             <cp:lastModifiedBy>Son Serpil</cp:lastModifiedBy>\
             <dcterms:created>2025-10-01T08:00:00Z</dcterms:created></cp:coreProperties>"
        ),
    );
    add(
        "docProps/app.xml",
        format!(
            "{HEAD}<Properties xmlns:vt=\"vt\"><Application>Microsoft Excel</Application>\
             <TitlesOfParts><vt:vector size=\"3\" baseType=\"lpstr\"><vt:lpstr>Satış</vt:lpstr>\
             <vt:lpstr>Mehmet Kaya</vt:lpstr><vt:lpstr>Tanımlı_Tülay</vt:lpstr></vt:vector></TitlesOfParts>\
             <Manager>Müdür Metin</Manager><Company>Şirket Şahin</Company></Properties>"
        ),
    );
    add(
        "docProps/custom.xml",
        format!(
            "{HEAD}<Properties xmlns:vt=\"vt\"><property fmtid=\"{{D5}}\" pid=\"2\" name=\"Onaylayan Olcay\">\
             <vt:lpwstr>Özel Özge</vt:lpwstr></property></Properties>"
        ),
    );
    add(
        "xl/_rels/workbook.xml.rels",
        relations(&[
            ("rId1", "worksheet", "worksheets/sheet1.xml"),
            ("rId2", "worksheet", "/xl/worksheets/sheet2.xml"),
            ("rId3", "sharedStrings", "sharedStrings.xml"),
            ("rId4", "styles", "styles.xml"),
            (
                "rId5",
                "pivotCacheDefinition",
                "pivotCache/pivotCacheDefinition1.xml",
            ),
            ("rId6", "person", "persons/person.xml"),
        ]),
    );
    add(
        "xl/workbook.xml",
        format!(
            "{HEAD}<workbook {MAIN}><fileSharing userName=\"Paylaşan Pelin\"/>\
             <x15ac:absPath url=\"C:\\Users\\kullanici.kemal\\\" xmlns:x15ac=\"x15ac\"/>\
             <sheets><sheet name=\"Satış\" sheetId=\"1\" r:id=\"rId1\"/>\
             <sheet name=\"Mehmet Kaya\" sheetId=\"2\" r:id=\"rId2\"/></sheets>\
             <definedNames><definedName name=\"_xlnm.Print_Area\" localSheetId=\"0\">'Satış'!$A$1:$H$5</definedName>\
             <definedName name=\"Tanımlı_Tülay\">'Mehmet Kaya'!$A$1</definedName>\
             <definedName name=\"Sabit\">\"Sabit Sibel\"</definedName></definedNames>\
             <calcPr calcId=\"191029\"/></workbook>"
        ),
    );
    add(
        "xl/styles.xml",
        format!(
            "{HEAD}<styleSheet {MAIN}><numFmts count=\"2\"><numFmt numFmtId=\"164\" formatCode=\"#,##0.00\\ &quot;TL&quot;\"/>\
             <numFmt numFmtId=\"165\" formatCode=\"&quot;Biçim Birol&quot;\\ 0\"/></numFmts>\
             <fonts count=\"1\"><font><name val=\"Calibri\"/></font></fonts>\
             <cellStyles count=\"2\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/>\
             <cellStyle name=\"Stil Suzan\" xfId=\"1\"/></cellStyles>\
             <tableStyles count=\"1\" defaultTableStyle=\"Varsayilan Vural\" defaultPivotStyle=\"PivotStyleLight16\">\
             <tableStyle name=\"Tablo Stili Temel\" count=\"0\"/></tableStyles><extLst><ext><x14:slicerStyles xmlns:x14=\"x14\" defaultSlicerStyle=\"Dilim Demet\"/>\
             <x15:timelineStyles xmlns:x15=\"x15\" defaultTimelineStyle=\"Zaman Zerrin\"/></ext></extLst></styleSheet>"
        ),
    );
    add(
        "xl/theme/theme1.xml",
        format!(
            "{HEAD}<a:theme xmlns:a=\"a\" name=\"Tema Teoman\"><a:themeElements><a:clrScheme name=\"Renk Refik\"/>\
             <a:fontScheme name=\"Office\"><a:latin typeface=\"Isik Dagitim Sans\"/></a:fontScheme><a:fmtScheme name=\"Bicim Bora\"/></a:themeElements>\
             <a:prstGeom><a:gd name=\"adj1\" fmla=\"val 5\"/></a:prstGeom></a:theme>"
        ),
    );
    let strings: String = STRINGS
        .iter()
        .map(|item| format!("<si>{item}</si>"))
        .collect();
    add(
        "xl/sharedStrings.xml",
        format!("{HEAD}<sst {MAIN} count=\"16\" uniqueCount=\"14\">{strings}</sst>"),
    );
    add(
        "xl/worksheets/sheet1.xml",
        format!(
            "{HEAD}<worksheet {MAIN}><sheetPr codeName=\"Sheet1\"/><sheetData>\
             <row r=\"1\" spans=\"1:8\"><c r=\"A1\" s=\"1\" t=\"s\"><v>0</v></c><c r=\"B1\" t=\"s\"><v>1</v></c>\
             <c r=\"C1\" t=\"s\"><v>2</v></c><c r=\"D1\" t=\"s\"><v>3</v></c><c r=\"E1\" t=\"s\"><v>4</v></c>\
             <c r=\"F1\" t=\"s\"><v>5</v></c><c r=\"G1\" t=\"s\"><v>6</v></c><c r=\"H1\"><v>2024</v></c></row>\
             <row r=\"2\"><c r=\"A2\" s=\"2\" t=\"s\"><v>7</v></c><c r=\"B2\" t=\"s\"><v>8</v></c>\
             <c r=\"C2\" s=\"3\"><v>1234.5</v></c><c r=\"D2\" s=\"3\"><v>45678.25</v></c><c r=\"E2\"><v>12</v></c>\
             <c r=\"F2\" t=\"s\"><v>10</v></c><c r=\"G2\" t=\"s\"><v>11</v></c><c r=\"H2\"><v>98765</v></c></row>\
             <row r=\"3\"><c r=\"A3\" t=\"inlineStr\"><is><t>Işık Dağıtım</t></is></c><c r=\"B3\" t=\"s\"><v>9</v></c>\
             <c r=\"C3\"><v>7.0000000000000007E-2</v></c><c r=\"D3\"><v>45678.25</v></c><c r=\"E3\"><v>5</v></c>\
             <c r=\"F3\" t=\"s\"><v>13</v></c><c r=\"G3\" t=\"s\"><v>13</v></c><c r=\"H3\" t=\"b\"><v>1</v></c></row>\
             <row r=\"4\"><c r=\"A4\" t=\"str\"><f>IF(B2=\"Ayşe Yılmaz\",A3,\"Yok\")</f><v>Işık Dağıtım</v></c>\
             <c r=\"B4\" t=\"str\"><f>INDEX('Mehmet Kaya'!A:A,2)</f><v>Formül Fikret</v></c>\
             <c r=\"C4\"><f>SUM(C2:C3)*1.2+Tablo_Taner[Tutar]</f><v>1481.4840000000002</v></c>\
             <c r=\"D4\"><f>D2*1.37+73500</f><v>136079.20250000001</v></c><c r=\"E4\"><f>E2+E3</f><v>17</v></c><c r=\"I4\"><f>LET(_xlpm.Değişken_Dilek,2,_xlpm.Değişken_Dilek*2)</f><v>4</v></c>\
             <c r=\"F4\" t=\"str\"><f>TEXT(TODAY(),\"gg.aa.yyyy\")&amp;\" Ayşe Yılmaz\"</f><v>01.10.2025 Ayşe Yılmaz</v></c>\
             <c r=\"G4\" t=\"e\"><f>VLOOKUP(\"Sabiha Sönmez\",A:B,2,0)</f><v>#N/A</v></c></row>\
             </sheetData><autoFilter ref=\"A1:G4\"><filterColumn colId=\"1\"><filters><filter val=\"Süzülen Sami\"/></filters></filterColumn><sortState ref=\"A1\"><sortCondition ref=\"A1\" customList=\"Sıra Sıla,Can\"/></sortState></autoFilter>\
             <conditionalFormatting sqref=\"B2\"><cfRule type=\"containsText\" text=\"Koşul Kenan\"><formula>NOT(ISERROR(SEARCH(\"Koşul Kenan\",B2)))</formula></cfRule></conditionalFormatting>\
             <dataValidations count=\"1\"><dataValidation type=\"list\" promptTitle=\"İpucu İlhan\" prompt=\"Seçen Seda\" sqref=\"B2\"><formula1>\"Ayşe Yılmaz,Liste Leyla\"</formula1></dataValidation></dataValidations>\
             <hyperlinks><hyperlink ref=\"A2\" r:id=\"rId1\" tooltip=\"Köprü Kerim\"/><hyperlink ref=\"A3\" location=\"'Mehmet Kaya'!A1\" display=\"Gör Gülay\"/></hyperlinks>\
             <pageSetup paperSize=\"9\" r:id=\"rId2\"/><headerFooter><oddHeader>&amp;LÜst Ülkü</oddHeader><oddFooter>&amp;CAlt Alper</oddFooter></headerFooter>\
             <drawing r:id=\"rId3\"/><legacyDrawing r:id=\"rId4\"/><yeni yer=\"Bilinmeyen Bülent\">Bambaşka Barış<alt>Asci Engin</alt></yeni><tableParts count=\"1\"><tablePart r:id=\"rId6\"/></tableParts></worksheet>"
        ),
    );
    add(
        "xl/worksheets/_rels/sheet1.xml.rels",
        relations(&[
            ("rId1", "hyperlink", "mailto:eposta.emre@sirket.example"),
            (
                "rId2",
                "printerSettings",
                "../printerSettings/printerSettings1.bin",
            ),
            ("rId3", "drawing", "../drawings/drawing1.xml"),
            ("rId4", "vmlDrawing", "../drawings/vmlDrawing1.vml"),
            ("rId5", "comments", "../comments1.xml"),
            ("rId6", "table", "../tables/table1.xml"),
            (
                "rId7",
                "threadedComment",
                "../threadedComments/threadedComment1.xml",
            ),
        ]),
    );
    add(
        "xl/printerSettings/printerSettings1.bin",
        "Yazıcı Yeliz".into(),
    );
    add(
        "xl/worksheets/sheet2.xml",
        format!(
            "{HEAD}<x:worksheet xmlns:x=\"x\"><x:sheetData><x:row><x:c t=\"inlineStr\"><x:is><x:t>Kuralsız Kübra</x:t></x:is></x:c>\
             <x:c><x:v>31415</x:v></x:c></x:row><x:row><x:c t=\"s\"><x:v>9</x:v></x:c></x:row></x:sheetData></x:worksheet>"
        ),
    );
    add(
        "xl/worksheets/_rels/sheet2.xml.rels",
        relations(&[("rId1", "pivotTable", "../pivotTables/pivotTable1.xml")]),
    );
    add(
        "xl/comments1.xml",
        format!(
            "{HEAD}<comments {MAIN}><authors><author>Yorumcu Yunus</author></authors><commentList><comment ref=\"A2\" authorId=\"0\"><text>\
             <r><t>Yorumcu Yunus:</t></r><r><t xml:space=\"preserve\">\nYorumda Yeşim var</t></r></text></comment></commentList></comments>"
        ),
    );
    add(
        "xl/threadedComments/threadedComment1.xml",
        format!("{HEAD}<ThreadedComments><threadedComment ref=\"A2\" id=\"{{1}}\"><text>Konuşan Koray</text></threadedComment></ThreadedComments>"),
    );
    add(
        "xl/persons/person.xml",
        format!("{HEAD}<personList><person displayName=\"Kişi Kadriye\" id=\"{{2}}\" userId=\"S::kisi.kadriye@sirket.example::1\" providerId=\"AD\"/></personList>"),
    );
    add(
        "xl/tables/table1.xml",
        format!(
            "{HEAD}<table {MAIN} id=\"1\" name=\"Tablo_Taner\" displayName=\"Tablo_Taner\" ref=\"A1:C3\"><tableColumns count=\"2\">\
             <tableColumn id=\"1\" name=\"Müşteri\" totalsRowLabel=\"Toplam Turgut\"/><tableColumn id=\"2\" name=\"Hale Tunç\">\
             <calculatedColumnFormula>Tablo_Taner[[#This Row],[Hale Tunç]]</calculatedColumnFormula></tableColumn></tableColumns>\
             <tableStyleInfo name=\"Tablo Stili Temel\" showRowStripes=\"1\"/></table>"
        ),
    );
    add(
        "xl/drawings/drawing1.xml",
        format!(
            "{HEAD}<xdr:wsDr xmlns:xdr=\"xdr\" xmlns:a=\"a\"><xdr:sp textlink=\"'Mehmet Kaya'!$A$1\"><xdr:nvSpPr><xdr:cNvPr id=\"2\" name=\"Şekil Şule\" descr=\"Resim Reha\"/></xdr:nvSpPr>\
             <xdr:txBody><a:p><a:r><a:t>Kutu Kutlu</a:t></a:r><a:r><a:t xml:space=\"preserve\"> ve ötesi</a:t></a:r></a:p></xdr:txBody></xdr:sp></xdr:wsDr>"
        ),
    );
    add(
        "xl/drawings/vmlDrawing1.vml",
        "<xml xmlns:v=\"v\" xmlns:x=\"x\"><v:shape id=\"_x0000_s1025\" alt=\"Eski Ercan\"><v:textbox><div style=\"a\"><font>Vml Vildan</font>Karışık Kaan<br/>Karma Kazım</div></v:textbox>\
         <x:ClientData ObjectType=\"Note\"><x:Row>1</x:Row></x:ClientData></v:shape></xml>"
            .into(),
    );
    add(
        "xl/drawings/_rels/drawing1.xml.rels",
        relations(&[("rId1", "chart", "../charts/chart1.xml")]),
    );
    add(
        "xl/charts/chart1.xml",
        format!(
            "{HEAD}<c:chartSpace xmlns:c=\"c\" xmlns:a=\"a\"><c:chart><c:title><c:tx><c:rich><a:p><a:r><a:t>Grafik Gonca</a:t></a:r></a:p></c:rich></c:tx></c:title><c:ser>\
             <c:tx><c:strRef><c:f>Satış!$C$1</c:f><c:strCache><c:ptCount val=\"1\"/><c:pt idx=\"0\"><c:v>Tutar</c:v></c:pt></c:strCache></c:strRef></c:tx>\
             <c:cat><c:strRef><c:f>Satış!$B$2:$B$3</c:f><c:strCache><c:pt idx=\"0\"><c:v>Ayşe Yılmaz</c:v></c:pt><c:pt idx=\"1\"><c:v>Eskiden Esra</c:v></c:pt></c:strCache></c:strRef></c:cat>\
             <c:val><c:numRef><c:f>Satış!$C$2:$C$3</c:f><c:numCache><c:formatCode>General</c:formatCode><c:pt idx=\"0\"><c:v>1234.5</c:v></c:pt></c:numCache></c:numRef></c:val>\
             <c:val><c:numRef><c:f>Satış!$D$2:$D$3</c:f><c:numCache><c:pt idx=\"0\"><c:v>45678.25</c:v></c:pt></c:numCache></c:numRef></c:val>\
             <c15:sqref xmlns:c15=\"c15\">'Mehmet Kaya'!$A$1:$A$2</c15:sqref></c:ser><c:pivotSource><c:name>[Kitap Kamil.xlsx]Satış!Özet</c:name></c:pivotSource></c:chart></c:chartSpace>"
        ),
    );
    add(
        "xl/pivotCache/pivotCacheDefinition1.xml",
        format!(
            "{HEAD}<pivotCacheDefinition {MAIN} r:id=\"rId1\" refreshedBy=\"Yenileyen Yasin\"><cacheSource type=\"worksheet\"><worksheetSource ref=\"A1:C3\" sheet=\"Satış\"/></cacheSource>\
             <cacheFields count=\"3\"><cacheField name=\"Yetkili\" numFmtId=\"0\"><sharedItems count=\"2\"><s v=\"Ayşe Yılmaz\"/><s v=\"Özet Özlem\"/></sharedItems></cacheField>\
             <cacheField name=\"Tutar\" numFmtId=\"4\"><sharedItems containsNumber=\"1\" minValue=\"0.5\" maxValue=\"8642.5\"/></cacheField>\
             <cacheField name=\"Hale Tunç\"><sharedItems/></cacheField></cacheFields></pivotCacheDefinition>"
        ),
    );
    add(
        "xl/pivotCache/_rels/pivotCacheDefinition1.xml.rels",
        relations(&[("rId1", "pivotCacheRecords", "pivotCacheRecords1.xml")]),
    );
    add(
        "xl/pivotCache/pivotCacheRecords1.xml",
        format!(
            "{HEAD}<pivotCacheRecords {MAIN} count=\"2\"><r><x v=\"0\"/><n v=\"8642.5\"/><s v=\"Kayıtta Kadir\"/></r>\
             <r><x v=\"1\"/><n v=\"0.5\"/><m/></r></pivotCacheRecords>"
        ),
    );
    add(
        "xl/pivotTables/pivotTable1.xml",
        format!(
            "{HEAD}<pivotTableDefinition {MAIN} name=\"PivotTable1\" cacheId=\"1\" dataCaption=\"Veri Vedat\"><pivotFields count=\"1\"><pivotField name=\"Alan Aliye\"><items count=\"1\"><item n=\"Öğe Ömer\" x=\"0\"/></items></pivotField></pivotFields>\
             <dataFields count=\"1\"><dataField name=\"Toplam Tolga\" fld=\"1\"/></dataFields></pivotTableDefinition>"
        ),
    );
    parts
}

/// One word of every name above, and the hidden numbers.
const REAL: &str = "Hale Tunç Örnek Tarım Ayşe Yılmaz İpek Işık Kaan Uslu Selim Rana Berna \
    Yavuz Asuman Adnan Serpil Tülay Metin Şahin Olcay Özge Pelin kemal Mehmet Kaya Sibel Birol Suzan \
    Dağıtım Yok Fikret Taner Sabiha Sönmez Sami Kenan İlhan Seda Leyla Kerim Gülay Ülkü Alper emre \
    sirket Yeliz Kübra Yunus Yeşim Koray Kadriye Turgut Şule Reha Kutlu ötesi Ercan Vildan Karışık Kazım Kamil Sıla Dilek Bülent Barış Engin Demet Zerrin Vural Temel Teoman Refik Bora Dagitim Gonca \
    Esra Yasin Özlem Kadir Vedat Aliye Ömer Tolga 1234.5 45678 98765 31415 7.0000000000000007E-2 \
    1481.48 136079 73500 1.37 8642.5";

fn pack(parts: &Parts) -> Vec<u8> {
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    archive.set_comment("Arşivci Ayla").unwrap();
    for (name, text) in parts {
        archive
            .start_file(name, SimpleFileOptions::default())
            .unwrap();
        archive.write_all(text.as_bytes()).unwrap();
    }
    archive.finish().unwrap().into_inner()
}

fn unpack(bytes: &[u8]) -> Parts {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    assert!(archive.comment().is_empty());
    let mut parts = Parts::new();
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).unwrap();
        let name = file.name().unwrap().to_string();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        parts.insert(name, text);
    }
    parts
}

fn real() -> Vec<&'static str> {
    REAL.split_whitespace().chain(["532 123"]).collect()
}

#[test]
fn no_part_of_the_copy_holds_a_real_value() {
    let desk = Desk::new(RULES);
    let source = workbook();
    let whole: String = source.values().map(String::as_str).collect();
    for value in real() {
        assert!(whole.contains(value), "{value} is not in the test file");
    }
    desk.write("real/a.xlsx", pack(&source));
    let said = desk.mask();
    let masked = desk.read("masked/a.xlsx");
    assert_eq!(holds(&masked, &["Ayla", "Arşivci"]), None);
    let masked = unpack(&masked);
    for (name, text) in &masked {
        // `Kişi_014` is a pseudonym and "Kişi Kadriye" a person: only the second word is real.
        assert_eq!(holds(text.as_bytes(), &real()), None, "{name}: {text}");
    }
    assert_eq!(holds(said.as_bytes(), &real()), None, "{said}");
    for part in [
        "Satış, column G",
        "Satış, column H",
        "column A",
        "printer settings",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    let mut left: Vec<_> = source
        .keys()
        .filter(|name| !masked.contains_key(*name))
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "docProps/thumbnail.jpeg",
            "xl/printerSettings/printerSettings1.bin"
        ]
    );
    for name in [
        "_rels/.rels",
        "xl/worksheets/_rels/sheet1.xml.rels",
        "xl/worksheets/sheet1.xml",
    ] {
        let text = &masked[name];
        assert!(
            !text.contains("thumbnail") && !text.contains("printerSettings"),
            "{text}"
        );
    }
    assert!(masked["xl/worksheets/sheet1.xml"].contains("<pageSetup paperSize=\"9\"/>"));
}

#[test]
fn the_copy_stays_a_workbook_that_makes_sense() {
    let desk = Desk::new(RULES);
    desk.write("real/a.xlsx", pack(&workbook()));
    desk.mask();
    let masked = unpack(&desk.read("masked/a.xlsx"));
    let sheet = &masked["xl/worksheets/sheet1.xml"];
    let strings = &masked["xl/sharedStrings.xml"];
    for kept in ["Müşteri", "Yetkili", "Tutar", "Maaş", "Adet", "Not"] {
        assert!(
            strings.contains(&format!("<si><t>{kept}</t></si>")),
            "{strings}"
        );
    }
    // The person has one pseudonym in cells, text, formulas, charts and pivot tables.
    let start = strings.find("Kişi_").unwrap();
    let name = &strings[start..start + "Kişi_000".len()];
    assert!(
        strings.contains(&format!("{name}'ın siparişi, Telefon_")),
        "{strings}"
    );
    assert!(
        strings.contains(&format!("<b/></rPr><t xml:space=\"preserve\">{name}</t>")),
        "{strings}"
    );
    assert!(
        sheet.contains(&format!("IF(B2=\"{name}\",A3,\"Değer_")),
        "{sheet}"
    );
    assert!(
        sheet.contains(&format!("&amp;\" {name}\"</f><v>01.10.2025 {name}</v>")),
        "{sheet}"
    );
    assert!(sheet.contains(&format!("<formula1>\"{name},")), "{sheet}");
    assert!(masked["xl/charts/chart1.xml"].contains(&format!("<c:v>{name}</c:v>")));
    assert!(
        masked["xl/pivotCache/pivotCacheDefinition1.xml"].contains(&format!("<s v=\"{name}\"/>"))
    );
    // Formats, places and what is not hidden stay as they were.
    for kept in [
        "<c r=\"A2\" s=\"2\" t=\"s\"><v>7</v></c>",
        "<c r=\"E2\"><v>12</v></c>",
        "<f>E2+E3</f><v>17</v>",
        "TEXT(TODAY(),\"gg.aa.yyyy\")",
        "<f>SUM(C2:C3)*\"Sayı_",
        "<row r=\"1\" spans=\"1:8\">",
    ] {
        assert!(sheet.contains(kept), "{kept}: {sheet}");
    }
    // The same sheet has the same name everywhere.
    let book = &masked["xl/workbook.xml"];
    let start = book.find("Sayfa_").unwrap();
    let tab = &book[start..start + "Sayfa_000".len()];
    assert!(
        book.contains(&format!("'{tab}'!$A$1")) && sheet.contains(&format!("INDEX('{tab}'!A:A,2)"))
    );
    assert!(sheet.contains(&format!("location=\"'{tab}'!A1\"")));
    assert!(masked["docProps/app.xml"].contains(&format!("<vt:lpstr>{tab}</vt:lpstr>")));
    // A style has one name, and what the formats name themselves stays.
    let styles = &masked["xl/styles.xml"];
    let start = styles.find("<tableStyle name=\"").unwrap() + "<tableStyle name=\"".len();
    let style = &styles[start..start + styles[start..].find('"').unwrap()];
    assert!(masked["xl/tables/table1.xml"].contains(&format!("<tableStyleInfo name=\"{style}\"")));
    assert!(styles.contains("defaultPivotStyle=\"PivotStyleLight16\""));
    let theme = &masked["xl/theme/theme1.xml"];
    assert!(theme.contains("<a:fontScheme name=\"Office\">") && theme.contains("name=\"adj1\""));
    // Multiplied numbers keep their ratio in the cell, the chart and the pivot table.
    let number = |text: &str, before: &str| -> f64 {
        let from = text
            .find(before)
            .unwrap_or_else(|| panic!("{before}: {text}"))
            + before.len();
        let digits = text[from..]
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.');
        digits.collect::<String>().parse().unwrap()
    };
    let factor = number(sheet, "<c r=\"C2\" s=\"3\"><v>") / 1234.5;
    assert!(factor > 2.4);
    let chart = number(
        &masked["xl/charts/chart1.xml"],
        "General</c:formatCode><c:pt idx=\"0\"><c:v>",
    );
    let pivot = number(
        &masked["xl/pivotCache/pivotCacheDefinition1.xml"],
        "maxValue=\"",
    );
    assert!((chart / 1234.5 - factor).abs() < 1e-6 && (pivot / 8642.5 - factor).abs() < 1e-6);
}

/// A program finds a sheet, a name and a column whatever their capitals, so the copy must too.
#[test]
fn a_formula_with_other_capitals_points_to_the_same_name() {
    let desk = Desk::new(RULES);
    let mut parts = workbook();
    let sheet = parts.get_mut("xl/worksheets/sheet1.xml").unwrap();
    assert!(sheet.contains("INDEX('Mehmet Kaya'!A:A,2)"));
    *sheet = sheet.replace("INDEX('Mehmet Kaya'!A:A,2)", "INDEX('MEHMET KAYA'!A:A,2)");
    desk.write("real/a.xlsx", pack(&parts));
    desk.mask();
    let masked = unpack(&desk.read("masked/a.xlsx"));
    let book = &masked["xl/workbook.xml"];
    let start = book.find("sheet name=\"Sayfa_").unwrap() + "sheet name=\"".len();
    let tab = &book[start..start + book[start..].find('"').unwrap()];
    let sheet = &masked["xl/worksheets/sheet1.xml"];
    assert!(
        sheet.contains(&format!("INDEX('{tab}'!A:A,2)")),
        "{tab}: {sheet}"
    );
}

#[test]
fn the_row_of_a_note_says_whose_last_name_it_has() {
    let desk = Desk::new(RULES);
    let mut parts = workbook();
    let strings = parts.get_mut("xl/sharedStrings.xml").unwrap();
    let note = "<r><t xml:space=\"preserve\">Ayşe Yıl</t></r><r><rPr><i/></rPr><t>maz'ın siparişi, 0532 123 45 67</t></r>";
    assert!(strings.contains(note));
    *strings = strings
        .replace(note, "<t>Yılmaz Hanım'ın siparişi</t>")
        // Somebody else with the same last name, in another row.
        .replace("<t>İpek Işık</t>", "<t>İpek Yılmaz</t>");
    desk.write("real/a.xlsx", pack(&parts));
    desk.mask();
    let masked = unpack(&desk.read("masked/a.xlsx"));
    let strings = &masked["xl/sharedStrings.xml"];
    let start = strings
        .find("<b/></rPr><t xml:space=\"preserve\">Kişi_")
        .unwrap();
    let digits = &strings[start..][strings[start..].find("Kişi_").unwrap() + "Kişi_".len()..][..3];
    let wanted = format!("<t>KişiSoyad_{digits} Hanım'ın siparişi</t>");
    assert!(strings.contains(&wanted), "{wanted}: {strings}");
}

#[test]
fn formulas_with_two_multiplied_numbers_are_reported() {
    let rules = RULES.replace("\"Adet\" = \"keep\"", "\"Adet\" = \"multiply\"");
    for (rules, formula, wanted) in [
        (&*rules, "C2/E2", true),
        (&*rules, "'SATIŞ'!C2*Satış!E2", true),
        (&*rules, "C2+E2", false),
        (RULES, "C2/E2", false),
    ] {
        let desk = Desk::new(rules);
        let mut parts = workbook();
        let sheet = parts.get_mut("xl/worksheets/sheet1.xml").unwrap();
        assert!(sheet.contains("<f>E2+E3</f>"));
        *sheet = sheet.replace("<f>E2+E3</f>", &format!("<f>{formula}</f>"));
        desk.write("real/a.xlsx", pack(&parts));
        let said = desk.mask();
        let part = "Formulas here multiply or divide two multiplied numbers";
        assert_eq!(said.contains(part), wanted, "{formula}: {said}");
        assert_eq!(
            said.contains("quantity or a ratio"),
            rules != RULES,
            "{said}"
        );
    }
}

/// `&L` puts what follows to the left, `&12` sets its size and `&B` makes it bold.
#[test]
fn the_codes_of_a_header_stay_outside_the_names() {
    let rules = RULES.replace("[file.columns]", "other_text = \"text\"\n[file.columns]");
    let desk = Desk::new(&rules);
    let header = "&amp;LAyşeYılmaz2&amp;C&amp;\"Arial,Bold\"&amp;12Ayşe Yılmaz&amp;R&amp;K00FF00Ayşe Yılmaz &amp;P&amp;&amp;&amp;N";
    let with = |header: &str| {
        let mut parts = workbook();
        let sheet = parts.get_mut("xl/worksheets/sheet1.xml").unwrap();
        assert!(sheet.contains("&amp;LÜst Ülkü"));
        *sheet = sheet.replace("&amp;LÜst Ülkü", header);
        parts
    };
    let real = with(header);
    desk.write("real/a.xlsx", pack(&real));
    desk.mask();
    let part = "xl/worksheets/sheet1.xml";
    let masked = unpack(&desk.read("masked/a.xlsx"));
    let sheet = &masked[part];
    for kept in [
        "<oddHeader>&amp;LKişi_",
        "&amp;C&amp;\"Arial,Bold\"&amp;12Kişi_",
        "&amp;R&amp;K00FF00Kişi_",
        " &amp;P&amp;&amp;&amp;N</oddHeader>",
    ] {
        assert!(sheet.contains(kept), "{kept}: {sheet}");
    }
    desk.unmask();
    let back = unpack(&desk.read("back/a.xlsx"));
    assert!(back[part].contains(header), "{}", back[part]);

    // The search does not see a name with a code in it, so the check has to.
    desk.write(
        "real/a.xlsx",
        pack(&with("&amp;LÖrnek Gıda &amp;BTarım A.Ş.")),
    );
    let said = printed(&desk.run(&["mask", "real", "other"]), 3);
    assert!(
        said.contains("a real value is left in xl/worksheets/sheet1.xml"),
        "{said}"
    );
    // The letter of a code is none of a name.
    desk.write("real/a.xlsx", pack(&with("&amp;LAle &amp;Bu")));
    desk.mask();
}

#[test]
fn a_workbook_comes_back_as_it_was() {
    let desk = Desk::new(RULES);
    let source = workbook();
    desk.write("real/a.xlsx", pack(&source));
    desk.mask();
    desk.unmask();
    let back = unpack(&desk.read("back/a.xlsx"));
    for (name, text) in &back {
        let mut wanted = source[name].clone();
        match name.as_str() {
            "_rels/.rels" | "xl/worksheets/_rels/sheet1.xml.rels" => {
                let gone = ["thumbnail", "printerSettings"];
                assert_eq!(
                    text.matches("<Relationship ").count() + 1,
                    wanted.matches("<Relationship ").count()
                );
                assert_eq!(holds(text.as_bytes(), &gone), None);
                continue;
            }
            "xl/worksheets/sheet1.xml" => {
                wanted = wanted
                    .replace(" r:id=\"rId2\"/><headerFooter>", "/><headerFooter>")
                    .replace("7.0000000000000007E-2", "0.070000000000000007")
                    // Two cells shared a string that is hidden in one of them only.
                    .replace(
                        "<c r=\"G3\" t=\"s\"><v>13</v></c>",
                        "<c r=\"G3\" t=\"inlineStr\"><is><t xml:space=\"preserve\">Evet</t></is></c>",
                    );
            }
            "xl/workbook.xml" => {
                wanted = wanted.replace("<calcPr ", "<calcPr fullCalcOnLoad=\"1\" ");
            }
            // The first piece takes the whole name when the look changes inside it.
            "xl/sharedStrings.xml" => {
                wanted = wanted
                    .replace(">Ayşe </t></r><r><t>Yılmaz<", ">Ayşe Yılmaz</t></r><r><t><")
                    .replace(
                        ">Ayşe Yıl</t>",
                        ">Ayşe Yılmaz'ın siparişi, 0532 123 45 67</t>",
                    )
                    .replace("<t>maz'ın siparişi, 0532 123 45 67</t>", "<t></t>");
            }
            _ => {}
        }
        assert_eq!(*text, wanted, "{name}");
    }
}

#[test]
fn other_text_can_be_shown_as_free_text() {
    let rules = RULES.replace("[file.columns]", "other_text = \"text\"\n[file.columns]");
    let desk = Desk::new(&rules);
    let mut parts = workbook();
    let comments = parts.get_mut("xl/comments1.xml").unwrap();
    *comments = comments.replace("Yorumda Yeşim var", "Ayşe Yıl</t></r><r><t>maz aradı");
    desk.write("real/a.xlsx", pack(&parts));
    desk.mask();
    let masked = unpack(&desk.read("masked/a.xlsx"));
    let comments = &masked["xl/comments1.xml"];
    assert!(
        comments.contains(" aradı") && comments.contains("Kişi_"),
        "{comments}"
    );
    assert_eq!(
        holds(comments.as_bytes(), &["Ayşe", "maz", "Yıl"]),
        None,
        "{comments}"
    );
    assert!(masked["xl/drawings/drawing1.xml"].contains("Kutu Kutlu"));
}

#[test]
fn one_shared_string_can_become_two_things() {
    let desk = Desk::new(RULES);
    let mut parts = workbook();
    // "Evet" is free text in column F, which shows it, and has no rule in column G.
    desk.write("real/a.xlsx", pack(&parts));
    desk.mask();
    let masked = unpack(&desk.read("masked/a.xlsx"));
    let sheet = &masked["xl/worksheets/sheet1.xml"];
    assert!(
        sheet.contains("<c r=\"F3\" t=\"s\"><v>13</v></c><c r=\"G3\" t=\"inlineStr\"><is>"),
        "{sheet}"
    );
    assert!(masked["xl/sharedStrings.xml"].contains("<si><t>Evet</t></si>"));
    // Nothing else shows it: without column F the string itself is hidden.
    let sheet = parts.get_mut("xl/worksheets/sheet1.xml").unwrap();
    *sheet = sheet.replace("<c r=\"F3\" t=\"s\"><v>13</v></c>", "");
    desk.write("real/a.xlsx", pack(&parts));
    desk.mask();
    let masked = unpack(&desk.read("masked/a.xlsx"));
    assert!(!masked["xl/sharedStrings.xml"].contains("Evet"));
}

#[test]
fn what_cannot_be_masked_is_refused() {
    let desk = Desk::new(RULES);
    let with = |name: &str, text: &str| {
        let mut parts = workbook();
        parts.insert(name.to_owned(), text.to_owned());
        pack(&parts)
    };
    let changed = |name: &str, from: &str, to: &str| {
        let mut parts = workbook();
        let part = parts.get_mut(name).unwrap();
        assert!(part.contains(from), "{from}");
        *part = part.replace(from, to);
        pack(&parts)
    };
    let cache = "xl/pivotCache/pivotCacheDefinition1.xml";
    let sheet = "xl/worksheets/sheet1.xml";
    let cases = [
        ("pictures", with("xl/media/image1.png", "x")),
        (
            "links to other workbooks",
            with("xl/externalLinks/externalLink1.xml", "<a/>"),
        ),
        ("macros", with("xl/vbaProject.bin", "x")),
        (
            "other files in it",
            with("xl/embeddings/oleObject1.bin", "x"),
        ),
        (
            "connection to a database",
            with("xl/connections.xml", "<a/>"),
        ),
        ("slicers", with("xl/slicers/slicer1.xml", "<a/>")),
        ("does not know", with("customXml/item1.xml", "<a/>")),
        ("does not know", with("xl/worksheets/Ayşe.xml", "<a/>")),
        (
            "rare kind",
            changed("xl/comments1.xml", "Yorumcu Yunus:", "<![CDATA[Yunus]]>"),
        ),
        (
            "not valid XML",
            changed("xl/comments1.xml", "</authors>", ""),
        ),
        (
            "scenarios",
            changed(sheet, "<hyperlinks>", "<scenarios/><hyperlinks>"),
        ),
        ("another workbook", changed(sheet, "E2+E3", "[1]Sayfa1!A1")),
        (
            "another workbook",
            changed(sheet, "E2+E3", "'C:\\Kaya\\[a.xlsx]b'!A1"),
        ),
        (
            "rare type",
            changed(sheet, "<c r=\"H3\" t=\"b\">", "<c r=\"H3\" t=\"d\">"),
        ),
        (
            "cell in it is built in an unknown way",
            changed(
                sheet,
                "<c r=\"H3\" t=\"b\">",
                "<c r=\"H3\" t=\"inlineStr\">",
            ),
        ),
        (
            "keep or multiply",
            changed(cache, "name=\"Tutar\"", "name=\"Maaş\""),
        ),
        (
            "calculated field",
            changed(cache, "name=\"Tutar\"", "name=\"Tutar\" formula=\"1\""),
        ),
        // A place that nothing in this program knows, with a name that the vault knows.
        (
            "real value is left in xl/styles.xml",
            changed(
                "xl/styles.xml",
                "<fonts",
                "<neu wo=\"Isik Dagitim\"/><fonts",
            ),
        ),
        (
            "property in it is a number",
            changed("docProps/custom.xml", "vt:lpwstr", "vt:i4"),
        ),
        ("password", b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1".to_vec()),
        (
            "not a workbook that can be read",
            b"PK\x03\x04 Ayse".to_vec(),
        ),
    ];
    for (index, (_, bytes)) in cases.iter().enumerate() {
        desk.write(&format!("real/{index:02}.xlsx"), bytes);
    }
    let said = printed(&desk.run(&["mask", "real", "masked"]), 3);
    for (index, (why, _)) in cases.iter().enumerate() {
        let line = said
            .lines()
            .find(|line| line.contains(&format!("{index:02}.xlsx: ")) && line.contains(why));
        assert!(line.is_some(), "{index} {why}: {said}");
    }
    assert_eq!(desk.files("masked"), [""; 0]);
    assert_eq!(holds(said.as_bytes(), &real()), None, "{said}");
}

#[test]
fn rows_above_the_header_have_no_rule() {
    let desk = Desk::new(&RULES.replace("[file.columns]", "header_row = 2\n[file.columns]"));
    let mut parts = workbook();
    let cell = |place: &str, text: &str| {
        format!("<c r=\"{place}\" t=\"inlineStr\"><is><t>{text}</t></is></c>")
    };
    let above = cell("A1", "Hazırlayan Hasan") + "<c r=\"B1\"><v>7654.25</v></c>";
    let below = "<c r=\"A3\"><v>8</v></c>".to_owned() + &cell("B3", "tamam");
    let sheet = "xl/worksheets/sheet1.xml";
    parts.insert(
        sheet.into(),
        format!(
            "<worksheet {MAIN}><sheetData><row r=\"1\">{above}</row><row r=\"2\">{}{}</row>\
             <row r=\"3\">{below}</row></sheetData></worksheet>",
            cell("A2", "Adet"),
            cell("B2", "Not")
        ),
    );
    desk.write("real/a.xlsx", pack(&parts));
    let said = desk.mask();
    assert!(said.contains("Satış, the rows above the header"), "{said}");
    let masked = unpack(&desk.read("masked/a.xlsx"));
    assert_eq!(holds(masked[sheet].as_bytes(), &["Hasan", "7654.25"]), None);
    assert!(masked[sheet].contains(&below), "{}", masked[sheet]);
}

#[test]
fn small_things_that_real_workbooks_have() {
    let desk = Desk::new(RULES);
    let mut parts = workbook();
    parts.insert(
        "xl/worksheets/sheet2.xml".into(),
        format!(
            "<worksheet {MAIN}><sheetData><row r=\"2\"><c r=\"A2\" t=\"inlineStr\"><is><t>20</t></is></c>\
             <c r=\"B2\"><f>4*5</f><v>20</v></c><c r=\"C2\"><v>20</v></c>\
             <c r=\"D2\" t=\"inlineStr\"><is><t>Sheet2 B5</t></is></c>\
             <c r=\"E2\" t=\"inlineStr\"><is><t>bir\r\niki</t></is></c><c r=\"F2\"/><c r=\"G2\"><v/></c>\
             <c r=\"H2\" t=\"inlineStr\"></c><c r=\"I2\" t=\"inlineStr\"/></row></sheetData>\
             <hyperlinks><hyperlink ref=\"D2\" location=\"'Sheet2'!B5\"/></hyperlinks></worksheet>"
        ),
    );
    desk.write("real/a.xlsx", pack(&parts));
    desk.mask();
    desk.unmask();
    let sheet = "xl/worksheets/sheet2.xml";
    let back = unpack(&desk.read("back/a.xlsx"));
    // XML reads both ends of a line as the same one.
    assert_eq!(back[sheet], parts[sheet].replace("\r\n", "\n"));
}

#[test]
fn pieces_of_a_comment_that_touch_come_back() {
    for rules in [
        RULES.to_owned(),
        RULES.replace("[file.columns]", "other_text = \"text\"\n[file.columns]"),
    ] {
        let desk = Desk::new(&rules);
        let mut parts = workbook();
        let comments = parts.get_mut("xl/comments1.xml").unwrap();
        *comments = comments.replace(
            "<r><t>Yorumcu Yunus:</t></r>",
            "<r><t>Ali</t></r><r><t>Veli</t></r><r><t>Sheet1</t></r><r><t>Can</t></r>\
             <r><t>Tel</t></r><r><t>05321234567</t></r><r><t>10000000146</t></r>",
        );
        desk.write("real/a.xlsx", pack(&parts));
        desk.mask();
        desk.unmask();
        let back = unpack(&desk.read("back/a.xlsx"));
        let text = |part: &str| part.replace("</t></r><r><t>", "");
        assert_eq!(
            text(&back["xl/comments1.xml"]),
            text(&parts["xl/comments1.xml"])
        );
    }
}

#[test]
fn an_agents_workbook_is_turned_back() {
    let desk = Desk::new(RULES);
    desk.write("real/a.xlsx", pack(&workbook()));
    desk.mask();
    let masked = unpack(&desk.read("masked/a.xlsx"));
    let sheet = &masked["xl/worksheets/sheet1.xml"];
    let hidden = |before: &str| {
        let from = sheet.find(before).unwrap() + before.len();
        sheet[from..]
            .chars()
            .take_while(|c| *c != '<')
            .collect::<String>()
    };
    let (salary, amount) = (
        hidden("<c r=\"D2\" s=\"3\" t=\"str\"><v>"),
        hidden("<c r=\"C2\" s=\"3\"><v>"),
    );
    let book = &masked["xl/workbook.xml"];
    let tab = &book[book.find("Sayfa_").unwrap()..][.."Sayfa_000".len()];
    // Another program puts all text into shared strings, and the agent adds a sheet and a picture.
    let mut parts = Parts::new();
    let mut add = |name: &str, text: String| drop(parts.insert(name.to_owned(), text));
    add(
        "xl/workbook.xml",
        format!("<workbook {MAIN}><sheets><sheet name=\"Satış\" r:id=\"a\"/><sheet name=\"{tab} özet\" r:id=\"b\"/></sheets></workbook>"),
    );
    add(
        "xl/_rels/workbook.xml.rels",
        relations(&[
            ("a", "worksheet", "worksheets/sheet1.xml"),
            ("b", "worksheet", "worksheets/sheet2.xml"),
        ]),
    );
    add(
        "xl/sharedStrings.xml",
        format!("<sst><si><t>Tutar</t></si><si><t>{salary}</t></si><si><t>Kişi_9999 ve {tab}'nın</t></si></sst>"),
    );
    add(
        "xl/worksheets/sheet1.xml",
        format!(
            "<worksheet><sheetData><row r=\"1\"><c r=\"A1\" t=\"s\"><v>0</v></c></row><row r=\"2\"><c r=\"A2\"><v>{amount}</v></c>\
             <c r=\"B2\" s=\"4\" t=\"s\"><v>1</v></c><c r=\"C2\" t=\"s\"><v>2</v></c><c r=\"D2\"><f>{tab}!A1+\"{salary}\"</f></c></row></sheetData></worksheet>"
        ),
    );
    add(
        "xl/worksheets/sheet2.xml",
        "<worksheet><sheetData/></worksheet>".into(),
    );
    add("xl/media/image1.png", "png".into());
    desk.write("masked/a.xlsx", pack(&parts));
    let said = desk.unmask();
    assert!(said.contains("Kişi_9999"), "{said}");
    let back = unpack(&desk.read("back/a.xlsx"));
    let sheet = &back["xl/worksheets/sheet1.xml"];
    for part in [
        "<c r=\"A2\"><v>1234.5</v></c>",
        "<c r=\"B2\" s=\"4\"><v>45678.25</v></c>",
        "<f>'Mehmet Kaya'!A1+45678.25</f>",
    ] {
        assert!(sheet.contains(part), "{part}: {sheet}");
    }
    assert!(back["xl/sharedStrings.xml"].contains("Kişi_9999 ve Mehmet Kaya'nın"));
    assert!(back["xl/workbook.xml"].contains("name=\"Mehmet Kaya özet\""));
    assert!(back["xl/workbook.xml"].contains("</sheets><calcPr fullCalcOnLoad=\"1\"/>"));
    assert_eq!(back["xl/media/image1.png"], "png");
}

/// Fonts, functions and the words of the formats are nobody, and what is hidden is not asked about.
/// What the user wrote is, once for each place.
#[test]
fn only_what_a_user_wrote_can_be_a_name() {
    let rules = format!("{RULES}\n[[file]]\nmatch = \"*\"\nother_text = \"text\"\n");
    let words = |rules: &str, parts: &Parts| {
        let desk = Desk::new(rules);
        desk.write("real/a.xlsx", pack(parts));
        desk.mask();
        let keys = KeySource::Given(Key::from_hex(KEY).unwrap());
        let vault = Vault::open(&desk.path("safe/vault"), &keys).unwrap();
        let rules = Rules::parse(rules).unwrap();
        let list = names::list(&desk.path("masked"), &rules, &vault).unwrap();
        assert!(list.unread.is_empty(), "{:?}", list.unread);
        // The heading is an ordinary word that can be a name: `tut` with an ending, or somebody.
        let open = list.open.into_iter().filter(|one| one.name != "Tutar");
        open.map(|one| (one.name, one.places)).collect::<Vec<_>>()
    };
    let mut parts = workbook();
    assert_eq!(words(RULES, &parts), []);

    let strings = parts.get_mut("xl/sharedStrings.xml").unwrap();
    let note = "<t>maz'ın siparişi, 0532 123 45 67</t>";
    assert!(strings.contains(note));
    *strings = strings.replace(note, "<t>maz'ın siparişi Vestell'e gitti</t>");
    assert_eq!(words(RULES, &parts), [("Vestell".to_owned(), 1)]);

    // Now the comments, headings and shapes are free text.
    let found = words(&rules, &parts);
    for name in ["Vestell", "Yeşim", "Kutlu", "Alper", "Gonca"] {
        let has = |(word, _): &(String, usize)| word.contains(name);
        assert!(found.iter().any(has), "{name}: {found:?}");
    }
    for word in ["Calibri", "VLOOKUP", "Sheet1", "adj1", "Office"] {
        let has = |(other, _): &(String, usize)| other.contains(word);
        assert!(!found.iter().any(has), "{word}: {found:?}");
    }
}
