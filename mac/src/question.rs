//! What ssh asks through SSH_ASKPASS, when it is run without a terminal.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Question {
    /// Answered with the word yes or no: whether to trust a host key.
    YesNo,
    /// Answered by how the program exits, such as whether an agent may sign.
    Allow,
    /// Nothing to answer; shown until ssh is done waiting.
    Notice,
    /// A password, passphrase or one-time code.
    Secret,
}

/// `hint` is SSH_ASKPASS_PROMPT.
pub fn classify(prompt: &str, hint: Option<&str>) -> Question {
    match hint {
        Some("confirm") => Question::Allow,
        Some("none") => Question::Notice,
        // The second is asked after an answer it did not understand.
        _ if prompt.contains("(yes/no") || prompt.contains("type 'yes'") => Question::YesNo,
        _ => Question::Secret,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions() {
        let host = "The authenticity of host 'a (::1)' can't be established.\n\
                    Are you sure you want to continue connecting (yes/no/[fingerprint])? ";
        assert_eq!(classify(host, None), Question::YesNo);
        assert_eq!(classify("Please type 'yes', 'no' or the fingerprint: ", None), Question::YesNo);
        assert_eq!(classify("me@a's password: ", None), Question::Secret);
        assert_eq!(classify("Allow use of key x?", Some("confirm")), Question::Allow);
        assert_eq!(classify("Confirm user presence for key x", Some("none")), Question::Notice);
    }
}
