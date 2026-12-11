use gib_core::validate_author;

#[test]
fn accepts_unicode_names_and_trims_only_outer_whitespace() {
    let author = "Luísa D'Ávila-Sá, Jr. <D'Avila+gib@example.co.uk>";
    let input = format!("  {author}  ");

    assert_eq!(validate_author(&input).unwrap(), author);
}

#[test]
fn accepts_ipv4_and_ipv6_address_literals_without_rewriting_them() {
    for author in [
        "Local Author <help@[192.0.2.1]>",
        "Local Author <help@[192.000.002.001]>",
        "Local Author <help@[IPv6:2001:DB8::1]>",
        "Local Author <help@[ipv6:::FFFF:192.000.002.001]>",
    ] {
        assert_eq!(validate_author(author), Ok(author));
    }
}

#[test]
fn rejects_missing_names_delimiters_and_malformed_addresses() {
    for author in [
        "José user@example.com",
        "José <user@example.com",
        "<user@example.com>",
        "José <user>",
        "José <user@>",
        "José <user@localhost>",
        "José <user@[]>",
        "José <user@[192.0.2]>",
        "José <user@[192.0.2.256]>",
        "José <user@[192.0000.2.1]>",
        "José <user@[192.0.+2.1]>",
        "José <user@[2001:db8::1]>",
        "José <user@[IPv6:2001:::1]>",
        "José <user@[IPv6:::ffff:192.0.2.256]>",
        "José <@example.com>",
        "José <user@-example.com>",
        "José <user@example..com>",
        "José <user@example.c_m>",
        "José <user@@example.com>",
        "José <user..other@example.com>",
        "José <user@example.com>, Other <other@example.com>",
    ] {
        assert!(validate_author(author).is_err(), "{author:?}");
    }
}

#[test]
fn rejects_line_breaks_and_control_characters_even_at_the_edges() {
    for author in [
        "José\r\n <user@example.com>",
        "José <user@example.com>\n",
        "José\t<sao@example.com>",
        "José\u{1b} <user@example.com>",
        "José\u{2028} <user@example.com>",
        "José\u{2029} <user@example.com>",
    ] {
        assert!(validate_author(author).is_err(), "{author:?}");
    }
}
