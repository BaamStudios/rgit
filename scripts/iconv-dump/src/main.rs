// SPDX-License-Identifier: MIT
//! Prints what encoding_rs encodes and decodes (input of gen-iconv-diff.py).
use std::io::Write;
fn main(){
    let label=std::env::args().nth(1).unwrap();
    let enc=encoding_rs::Encoding::for_label(label.as_bytes()).unwrap();
    let mut o=std::io::BufWriter::new(std::io::stdout());
    // encode
    for cp in 0x80u32..=0x2FFFF { let Some(c)=char::from_u32(cp) else {continue};
        let mut b=[0u8;4]; let s=c.encode_utf8(&mut b);
        let (out,e,err)=enc.encode(s);
        let ok = !err && enc.output_encoding()==enc;
        let _=e;
        if ok { writeln!(o,"E {:x} {}",cp,out.iter().map(|x|format!("{:02x}",x)).collect::<String>()).unwrap(); }
    }
    // decode
    let mut seqs:Vec<Vec<u8>>=vec![];
    for a in 0x80u32..=0xFF { seqs.push(vec![a as u8]); }
    for a in 0x81u32..=0xFE { for b in 0x30u32..=0xFE { seqs.push(vec![a as u8,b as u8]); } }
    for s in seqs { let (t,err)=enc.decode_without_bom_handling(&s);
        if !err { let mut ch=t.chars(); if let (Some(c),None)=(ch.next(),ch.next()) { writeln!(o,"D {} {:x}",s.iter().map(|x|format!("{:02x}",x)).collect::<String>(),c as u32).unwrap(); } } }
}
