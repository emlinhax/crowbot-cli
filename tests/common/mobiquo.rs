//! What a forum's Tapatalk plugin answers, in XML-RPC, for every fake forum.

use base64::Engine;

pub fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

pub fn words(text: &str) -> String {
    format!("<base64>{}</base64>", b64(text))
}

pub fn string(value: &str) -> String {
    format!("<string>{value}</string>")
}

pub fn boolean(value: bool) -> String {
    format!("<boolean>{}</boolean>", u8::from(value))
}

pub fn array(values: &[String]) -> String {
    let values: String = values
        .iter()
        .map(|v| format!("<value>{v}</value>"))
        .collect();
    format!("<array><data>{values}</data></array>")
}

pub fn fields(members: &[(&str, String)]) -> String {
    let members: String = members
        .iter()
        .map(|(name, v)| format!("<member><name>{name}</name><value>{v}</value></member>"))
        .collect();
    format!("<struct>{members}</struct>")
}

pub fn response(value: &str) -> String {
    format!(
        "<?xml version=\"1.0\"?><methodResponse><params><param><value>{value}</value></param>\
         </params></methodResponse>"
    )
}

pub fn logged_in(username: &str) -> String {
    response(&fields(&[
        ("result", boolean(true)),
        ("user_id", string("5")),
        ("username", words(username)),
    ]))
}

/// A refusal, which plugins send as an ordinary answer.
pub fn refused(why: &str) -> String {
    response(&fields(&[
        ("result", boolean(false)),
        ("result_text", words(why)),
    ]))
}
