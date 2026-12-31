//! A Tapatalk mobiquo `login` reply, shared by the forum module's unit-test fake and the e2e fake
//! crowbot, so both answer a password the way the other parses it.

use base64::Engine;

/// `Some(username)`: the login succeeded and carries that username; `None`: the refusal real
/// plugins send for a wrong password.
pub fn login_response(username: Option<&str>) -> String {
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let members = match username {
        Some(name) => format!(
            "<member><name>result</name><value><boolean>1</boolean></value></member>\
             <member><name>user_id</name><value><string>5</string></value></member>\
             <member><name>username</name><value><base64>{}</base64></value></member>",
            b64(name)
        ),
        None => format!(
            "<member><name>result</name><value><boolean>0</boolean></value></member>\
             <member><name>result_text</name><value><base64>{}</base64></value></member>",
            b64("Wrong password")
        ),
    };
    format!(
        "<?xml version=\"1.0\"?><methodResponse><params><param><value><struct>{members}\
         </struct></value></param></params></methodResponse>"
    )
}
