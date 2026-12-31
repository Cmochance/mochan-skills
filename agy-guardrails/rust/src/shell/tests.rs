use super::*;

#[test]
fn splits_segments_with_quotes_noclobber_comments_and_escaped_ops() {
    let segs = split_segments(
        "echo \"a; b && c\" >| out.txt && echo 'x | y' # comment ; ignored\nrm foo & echo bar",
    );
    assert_eq!(segs.len(), 4);
    assert_eq!(segs[1].connector, Connector::And);

    // `${#x}` and `}#` must NOT start comments.
    let segs_len = split_segments("echo ${#x} > .eslintrc.json && echo }# && rm a");
    assert_eq!(segs_len.len(), 3);
    assert!(segs_len[0].text.contains("> .eslintrc.json"));

    // Escaped `\>|` and `\>&` must still split at unescaped `|` and `&`.
    let segs_esc = split_segments(r"echo \>| tee .eslintrc.json && echo \>& rm a");
    assert_eq!(segs_esc.len(), 4);
    assert_eq!(segs_esc[1].connector, Connector::Pipe);
}

#[test]
fn handles_line_continuations_heredocs_case_arith_and_substitutions() {
    let segs = split_segments("git \\\n  commit -m 'ok'");
    assert_eq!(
        tokenize_words(&segs[0].text),
        vec!["git", "commit", "-m", "ok"]
    );

    let hd = split_segments("cat <<EOF >/dev/null\ndon't break\nEOF\nrm .eslintrc.json");
    assert_eq!(hd.len(), 2);
    assert_eq!(tokenize_words(&hd[1].text), vec!["rm", ".eslintrc.json"]);

    // R2-3: multiline `$(...)` inside unquoted heredoc
    let hd_ml = split_segments("cat <<EOF >/dev/null\n$(\nrm .eslintrc.json\n)\nEOF");
    assert_eq!(hd_ml[0].substitutions, vec!["\nrm .eslintrc.json\n"]);

    // R2-1: double-quoted `"$((1))"` must NOT jam arithmetic scanning for the rest of the line
    let dq_arith = split_segments(r#"echo "$((1))" && rm .eslintrc.json"#);
    assert_eq!(dq_arith.len(), 2);
    assert_eq!(
        tokenize_words(&dq_arith[1].text),
        vec!["rm", ".eslintrc.json"]
    );

    // R2-2: heredoc, comment `)`, and `case` inside `"$(...)"`
    let msg_hd =
        split_segments("MSG=\"$(cat <<'EOF'\ndon't break\nEOF\n)\" && git commit -m \"$MSG\"");
    assert_eq!(msg_hd.len(), 2);
    assert_eq!(tokenize_words(&msg_hd[1].text)[0], "git");

    let cmt_sub = split_segments("echo \"$(\n# )\nrm .eslintrc.json\n)\"");
    assert!(cmt_sub[0].substitutions[0].contains("rm .eslintrc.json"));

    let case_sub = split_segments(r#"echo "$(case x in x) rm .eslintrc.json;; esac)""#);
    assert!(case_sub[0].substitutions[0].contains("rm .eslintrc.json"));

    // R2-5: `(case ...)` and trailing redir after `)`
    let sub_case = split_segments("(case x in x) rm .eslintrc.json;; esac)");
    assert!(
        sub_case
            .iter()
            .any(|s| tokenize_words(&s.text) == vec!["rm", ".eslintrc.json"])
    );
    let trail_redir = split_segments("(cd /tmp && echo '{}') > .eslintrc.json");
    assert_eq!(trail_redir.len(), 3);
    assert_eq!(trail_redir[1].closes, 1);
    assert!(trail_redir[2].text.contains("> .eslintrc.json"));
}

#[test]
fn extracts_redirections_for_bash_zsh_and_brackets() {
    let (_, t1) = extract_redirections_and_clean(r#"echo "x > .eslintrc.json" 2>&1"#);
    assert!(t1.is_empty());

    let (_, t_dq_arith) = extract_redirections_and_clean(r#"echo "$((1))" > .eslintrc.json"#);
    assert_eq!(t_dq_arith, vec![".eslintrc.json"]);

    let (_, t_zsh) = extract_redirections_and_clean("echo hi >>& .eslintrc.json >&| a.txt");
    assert_eq!(t_zsh, vec![".eslintrc.json", "a.txt"]);

    let segs_br =
        split_segments(r#"if [[ "$a" > ".eslintrc.json" && "$b" == "x" ]]; then echo ok"#);
    assert_eq!(segs_br.len(), 2);
    let (_, t_br) = extract_redirections_and_clean(&segs_br[0].text);
    assert!(t_br.is_empty());

    // R2-9: process substitution inside `[[ ... ]]` and comment `# ]]` inside multiline `[[ ... ]]`
    let proc_br = split_segments("[[ -e <(rm .eslintrc.json) ]]");
    assert_eq!(proc_br[0].substitutions, vec!["rm .eslintrc.json"]);
    let cmt_br = split_segments("[[ \n # ]] '\n 1 == 1 ]] && rm .eslintrc.json");
    assert_eq!(cmt_br.len(), 2);
    assert_eq!(
        tokenize_words(&cmt_br[1].text),
        vec!["rm", ".eslintrc.json"]
    );
}

#[test]
fn decodes_octal_unicode_ansi_c_and_unwraps_wrappers() {
    assert_eq!(
        tokenize_words(r#"rm $'\056eslintrc.json' $'\u002eeslintrc.json' $".eslintrc.json""#),
        vec!["rm", ".eslintrc.json", ".eslintrc.json", ".eslintrc.json"]
    );

    let w1 = tokenize_words("env -C a -C b env -C c -S '-v GIT_DIR=/x git commit'");
    let u1 = unwrap_command_prefix(&w1);
    assert_eq!(u1.chdirs, vec!["b", "c"]);
    assert_eq!(u1.env_vars, vec![("GIT_DIR".into(), "/x".into())]);
    assert_eq!(u1.words, vec!["git", "commit"]);

    // R2-6: short clusters on env/exec + POSIX `time -p`
    let w2 = tokenize_words("env -iS '-C sub rm a'");
    let u2 = unwrap_command_prefix(&w2);
    assert!(u2.clear_env);
    assert_eq!(u2.chdirs, vec!["sub"]);
    assert_eq!(u2.words, vec!["rm", "a"]);

    let w3 = tokenize_words("time -p exec -ca fake git commit -m x");
    let u3 = unwrap_command_prefix(&w3);
    assert!(u3.clear_env);
    assert_eq!(u3.words, vec!["git", "commit", "-m", "x"]);
}

#[test]
fn binds_heredocs_to_owning_segments_and_respects_quoted_delimiter() {
    // Quoted delimiter must store full body in owning segment without extracting substitutions.
    let quoted = split_segments("cat <<'EOF'\n$(rm .eslintrc.json)\nCo-Authored-By: Claude\nEOF");
    assert_eq!(quoted.len(), 1);
    assert!(quoted[0].substitutions.is_empty());
    assert_eq!(
        quoted[0].heredocs,
        vec!["$(rm .eslintrc.json)\nCo-Authored-By: Claude"]
    );

    // Unquoted delimiter stores body AND extracts substitutions into the owning segment.
    let unquoted = split_segments("cat <<EOF | git commit -F -\nhello $(echo hi)\nEOF");
    assert_eq!(unquoted.len(), 2);
    assert_eq!(unquoted[0].heredocs, vec!["hello $(echo hi)"]);
    assert_eq!(unquoted[0].substitutions, vec!["echo hi"]);
    assert!(unquoted[1].heredocs.is_empty());
    assert!(unquoted[1].substitutions.is_empty());

    // Semicolon-separated commands on same line bind each heredoc to its own segment.
    let multi = split_segments("cmd1 <<'A'; cmd2 <<'B'\nbody-a\nA\nbody-b\nB");
    assert_eq!(multi.len(), 2);
    assert_eq!(multi[0].heredocs, vec!["body-a"]);
    assert_eq!(multi[1].heredocs, vec!["body-b"]);
}

#[test]
fn tokenizes_raw_words_pure_assignments_and_redirs_with_quote_boundaries() {
    let raw = tokenize_raw_words(r#"! WT="/a/$B/${C}" 'LIT=$WT' \$WT ~/repo $(echo x) ${D:-1}"#);
    assert!(raw[0].bare_prefix);
    assert_eq!(raw[1].bare_assignment, Some(("WT".into(), AssignOp::Set)));
    assert_eq!(raw[1].static_lhs, Some(("WT".into(), AssignOp::Set)));
    assert_eq!(
        raw[1].parts,
        vec![
            WordPart::Literal("WT=/a/".into()),
            WordPart::SimpleVar("B".into()),
            WordPart::Literal("/".into()),
            WordPart::SimpleVar("C".into()),
        ]
    );
    assert_eq!(raw[2].bare_assignment, None);
    assert_eq!(raw[2].static_lhs, Some(("LIT".into(), AssignOp::Set)));
    assert_eq!(raw[2].parts, vec![WordPart::Literal("LIT=$WT".into())]);
    assert_eq!(raw[3].parts, vec![WordPart::Literal("$WT".into())]);
    assert!(matches!(raw[4].parts[0], WordPart::Dynamic(_)));
    assert!(matches!(raw[5].parts[0], WordPart::Dynamic(_)));
    assert!(matches!(raw[6].parts[0], WordPart::Dynamic(_)));

    // Pure assignment detection distinguishes bare `!` / `WT=` / `WT+=` from quoted forms.
    let pure = tokenize_raw_words(r#"! A="1" B+="${A}/2""#);
    let (neg, pairs) = extract_pure_assignments(&pure).expect("pure assignment");
    assert!(neg);
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].1, AssignOp::Set);
    assert_eq!(pairs[1].1, AssignOp::Append);

    let quoted_bang = tokenize_raw_words(r#"'!' WT="/a""#);
    assert!(extract_pure_assignments(&quoted_bang).is_none());

    let quoted_eq = tokenize_raw_words(r#"WT\=/a"#);
    assert!(extract_pure_assignments(&quoted_eq).is_none());

    // Single-pass resolve does not re-expand literal `$WT` stored in `LIT`.
    let mut vars = VarMap::new();
    vars.insert("LIT".into(), VarEntry::Static("$WT".into()));
    vars.insert("WT".into(), VarEntry::Static("/clean".into()));
    let resolved = resolve_words(&tokenize_raw_words(r#""$LIT" "$WT" "$UNK""#), &vars);
    assert_eq!(resolved[0].text, "$WT");
    assert!(!resolved[0].has_unresolved);
    assert_eq!(resolved[1].text, "/clean");
    assert!(!resolved[1].has_unresolved);
    assert!(resolved[2].has_unresolved);
    assert_eq!(resolved[2].first_unresolved_offset, Some(0));

    // Raw redirection extraction distinguishes overwrite vs append and records file input redir.
    let (_, targets, had_any, had_file_in) =
        extract_redirections_and_clean_raw_with_flag(r#"printf hi > "$A" >> "$B" <> "$C" < /in"#);
    assert!(had_any);
    assert!(had_file_in);
    assert_eq!(targets.len(), 3);
    assert!(!targets[0].append);
    assert!(targets[1].append);
    assert!(targets[2].append);
    let (_, raw_targets) = extract_redirections_and_clean_raw(r#"echo hi &> "$OUT" &>> "$LOG""#);
    assert_eq!(raw_targets.len(), 2);
    assert!(!raw_targets[0].append);
    assert!(raw_targets[1].append);
}
