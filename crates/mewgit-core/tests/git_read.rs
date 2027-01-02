//! `git_read::RepoReader` の統合テスト。実リポジトリを一時ディレクトリに作って読む。

use std::fs;

use mewgit_core::git_read::{
    parse_oid, reword_message_path, BranchList, DiffTarget, GitReadError, Head, InProgressOp,
    Inclusion, LogPage, Oid, RefLabel, RefusedReword, RepoReader, Step, Upstream, UpstreamConfig,
};
use mewgit_core::test_util::{BareRepo, TestRepo};

#[test]
fn open_finds_the_repository_from_a_subdirectory() {
    let repo = TestRepo::init();
    repo.commit("first");
    let nested = repo.path().join("a/b");
    fs::create_dir_all(&nested).unwrap();

    let reader = RepoReader::open(&nested).unwrap();

    // 渡したパスではなく、見つかったワークツリーのルートを返す。
    assert_eq!(reader.workdir(), repo.path());
}

#[test]
fn open_rejects_a_bare_repository() {
    let repo = BareRepo::init();

    let err = RepoReader::open(repo.path()).unwrap_err();

    assert!(
        matches!(err, GitReadError::BareRepository { .. }),
        "bare を拒否していません: {err:?}"
    );
    // libgit2 の末尾区切りを残さない。
    assert!(
        !err.to_string().contains("/ は"),
        "パスの末尾に区切りが残っています: {err}"
    );
}

#[test]
fn open_rejects_a_reftable_repository() {
    // git 2.45 より前は reftable を作れないので、設定だけを書く。見るのは `open` の
    // 判定で、ref は読まない。`files` と書いてあるものは通す。
    let repo = TestRepo::init();
    repo.git(&["config", "core.repositoryFormatVersion", "1"]);
    let config = repo.path().join(".git/config");
    let base = fs::read_to_string(&config).unwrap();
    let open_as = |format: &str| {
        let body = format!("{base}[extensions]\n\trefstorage = {format}\n");
        fs::write(&config, body).unwrap();
        RepoReader::open(repo.path())
    };

    assert!(open_as("files").is_ok());
    let err = open_as("reftable").unwrap_err();
    assert!(
        matches!(&err, GitReadError::UnsupportedRefStorage { format, .. } if format == "reftable"),
        "予期しないエラーです: {err:?}"
    );
}

#[test]
fn open_fails_outside_a_repository() {
    // `discover` は上に辿るので、ワークスペース内ではなく一時ディレクトリで試す。
    let dir = tempfile::tempdir().unwrap();

    let err = RepoReader::open(dir.path()).unwrap_err();

    assert!(
        matches!(err, GitReadError::Open { .. }),
        "open のエラーになっていません: {err:?}"
    );
    // どこを開こうとして失敗したかがメッセージに出る。
    assert!(err.to_string().contains(&dir.path().display().to_string()));
}

#[test]
fn open_normalizes_the_workdir_path() {
    let repo = TestRepo::init();
    let reader = RepoReader::open(repo.path()).unwrap();

    // libgit2 は末尾に区切りを付けた `/…/repo/` を返す。`Path` の比較は区切りを
    // 無視するので、文字列で見る。
    let workdir = reader.workdir().to_string_lossy().into_owned();
    assert!(
        !workdir.ends_with('/'),
        "末尾に区切りが残っています: {workdir}"
    );
}

#[test]
fn remotes_returns_every_remote_sorted_by_name() {
    let repo = TestRepo::init();
    repo.git(&[
        "remote",
        "add",
        "upstream",
        "git@github.com:upstream/mewgit.git",
    ]);
    repo.git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/me/mewgit.git",
    ]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let remotes = reader.remotes().unwrap();

    let pairs: Vec<(&str, &str)> = remotes
        .iter()
        .map(|r| (r.name.as_str(), r.url.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("origin", "https://github.com/me/mewgit.git"),
            ("upstream", "git@github.com:upstream/mewgit.git"),
        ]
    );
}

#[test]
fn remotes_read_the_default_branch_from_the_remote_head_symref_when_it_can_be_stripped() {
    // `refs/remotes/<name>/HEAD` が指すブランチを `head_branch` に入れる（02）。
    // **生の `refs/remotes/origin/main` のままでは PR の base に載せられない**ので、
    // 接頭辞を剥がす。
    //
    // **symref は `git symbolic-ref` で書く。** clone と `git fetch` が書くのと
    // 同じもので（実測 2026-09-21、git 2.55 の `env -i` 一時リポジトリ:
    // clone 直後と `remote add` + `fetch` のあとはどちらも
    // `refs/remotes/origin/HEAD -> refs/remotes/origin/main`）、ここでリモートを
    // 立てずに済む。
    let repo = TestRepo::init();
    repo.git(&[
        "remote",
        "add",
        "origin",
        "https://github.com/me/mewgit.git",
    ]);
    repo.git(&["remote", "add", "upstream", "git@github.com:up/mewgit.git"]);
    repo.git(&["remote", "add", "fork", "git@github.com:fork/mewgit.git"]);
    repo.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/trunk",
    ]);
    // 剥がせない値は `None`（02）。**`refs/heads/main` をそのまま返すと**、
    // PR の base に `refs/heads/main` が載って GitHub が 422 を返す。
    repo.git(&["symbolic-ref", "refs/remotes/fork/HEAD", "refs/heads/main"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let remotes = reader.remotes().unwrap();

    let heads: Vec<(&str, Option<&str>)> = remotes
        .iter()
        .map(|r| (r.name.as_str(), r.head_branch.as_deref()))
        .collect();
    // **`Some` と `None` を 1 本で見る。** `None` だけを見る assert は、symref を
    // 1 行も書かなくても通る（`.claude/rules/testing.md` の「否定を見る assert は…」）。
    // `upstream` が `None` なのは、一度も fetch していないリモートの形（02）。
    // `fork` は symref が在っても剥がせない形で、`upstream` とは別の理由の `None`。
    assert_eq!(
        heads,
        [
            ("fork", None),
            ("origin", Some("trunk")),
            ("upstream", None)
        ]
    );
}

#[test]
fn remotes_is_empty_without_any_remote() {
    let repo = TestRepo::init();
    let reader = RepoReader::open(repo.path()).unwrap();

    assert_eq!(reader.remotes().unwrap(), []);
}

#[test]
fn refs_leave_local_branches_to_the_branch_list() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.git(&["branch", "topic"]);
    repo.git(&["tag", "v1"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let index = reader.refs().unwrap();

    // ローカルブランチのラベルは `ui` が一覧の行から引く（02 の「refs とラベル」）。
    // 同じコミットのタグは載るので、索引が空なだけでは通らない。
    let names: Vec<&str> = index.labels(first).iter().map(RefLabel::name).collect();
    assert_eq!(names, ["v1"]);
}

#[test]
fn refs_peels_annotated_tags_to_the_commit() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.git(&["tag", "light"]);
    // annotated tag は tag オブジェクトを指すので、peel しないとこの行に乗らない。
    repo.git(&["tag", "-a", "heavy", "-m", "annotated"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let index = reader.refs().unwrap();

    let tags: Vec<&str> = index
        .labels(first)
        .iter()
        .filter(|label| matches!(label, RefLabel::Tag { .. }))
        .map(RefLabel::name)
        .collect();
    assert_eq!(tags, ["heavy", "light"]);
}

#[test]
fn refs_keeps_remote_branches_without_duplicating_the_symbolic_head() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    // clone せずにリモート追跡 ref だけを作る。
    repo.git(&["update-ref", "refs/remotes/origin/main", &first.to_string()]);
    repo.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let index = reader.refs().unwrap();

    // origin/HEAD を解決すると origin/main が 2 つになる。
    let remotes: Vec<&str> = index
        .labels(first)
        .iter()
        .filter(|label| matches!(label, RefLabel::Remote { .. }))
        .map(RefLabel::name)
        .collect();
    assert_eq!(remotes, ["origin/main"]);
    // **名前からも引ける**（PR 作成の `head` の候補。01 の「head の組み立て」）。
    assert_eq!(index.remote_oid("origin/main"), Some(first));
    assert_eq!(index.remote_oid("origin/other"), None);
    // ローカルブランチの名前では引けない。
    assert_eq!(index.remote_oid("main"), None);
}

#[test]
fn refs_are_sorted_by_kind_then_name() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.git(&["tag", "v2"]);
    repo.git(&["tag", "v1"]);
    repo.git(&["update-ref", "refs/remotes/origin/main", &first.to_string()]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let index = reader.refs().unwrap();

    let names: Vec<&str> = index.labels(first).iter().map(RefLabel::name).collect();
    assert_eq!(names, ["origin/main", "v1", "v2"]);
}

#[test]
fn refs_ignores_the_stash() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.git(&["tag", "v1"]);
    repo.write_worktree_file("file.txt", b"dirty\n");
    repo.git(&["stash", "push", "-m", "wip"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let index = reader.refs().unwrap();

    // stash コミットは first を親に持つ別コミットなので、first の行にも自分の行にも
    // ラベルは付かない（stash は stash ペインの担当）。
    let stash = repo.rev_parse("refs/stash");
    assert_eq!(index.labels(stash), []);
    let names: Vec<&str> = index.labels(first).iter().map(RefLabel::name).collect();
    assert_eq!(names, ["v1"]);
}

#[test]
fn refs_skips_a_tag_that_cannot_be_peeled_to_a_commit() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    // tree を直接指すタグ。commit まで辿れないのでグラフのどの行にも乗らない。
    repo.git(&["tag", "treetag", "HEAD^{tree}"]);
    repo.git(&["tag", "v1"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let index = reader.refs().unwrap();

    let names: Vec<&str> = index.labels(first).iter().map(RefLabel::name).collect();
    assert_eq!(names, ["v1"]);
    assert_eq!(index.labels(repo.rev_parse("HEAD^{tree}")), []);
}

/// `head_row` の指す行の名前。判別（`head()`）と行の位置を別々の答えから見るため。
fn head_row_name(list: &BranchList) -> Option<&str> {
    list.head_row()
        .map(|row| list.branches()[row].name.as_str())
}

#[test]
fn branches_reads_the_tracking_config_of_an_unregistered_remote() {
    // **`app` はこの値で fork から出した PR を当てる**（01 の「現ブランチの PR」）。
    // リモートを登録しないのは、読むのが config だけだから（リモート名を URL に直すのは
    // `app` の仕事。`gh pr checkout` は名前ではなく URL を書く）。
    //
    // **`None` の側だけを見ない。** あれは設定を 1 行も書かなくても自明に通るので、
    // 入力を踏んだ証拠にならない（`merge` を足すと `Some` に変わるところまで見る）。
    let repo = TestRepo::init();
    repo.commit("first");
    repo.git(&["config", "branch.main.remote", "fork"]);

    // **開き直す。** git2 の config は変更を stat で見るので、同じ `RepoReader` を
    // 使い回すと 1 秒以内の書き換えを拾わないことがある。
    let tracking = || {
        let branches = RepoReader::open(repo.path())
            .unwrap()
            .branches()
            .unwrap()
            .branches()
            .to_vec();
        let main = branches.into_iter().find(|b| b.name == "main").unwrap();
        main.upstream_config
    };
    assert_eq!(tracking(), None, "`merge` が無いのに追跡先を返している");

    repo.git(&["config", "branch.main.merge", "refs/heads/main"]);

    assert_eq!(
        tracking(),
        Some(UpstreamConfig {
            remote: "fork".to_string(),
            merge: "refs/heads/main".to_string(),
        })
    );
}

#[test]
fn branches_reports_a_detached_head_without_a_head_row() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.commit("second");
    repo.git(&["checkout", "--detach", &first.to_string()]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let list = reader.branches().unwrap();

    assert_eq!(list.head(), Head::Detached(first));
    assert_eq!(head_row_name(&list), None);
    // 行は HEAD にならないだけで残る。
    assert_eq!(list.branches().len(), 1);
}

#[test]
fn branches_reports_a_head_outside_refs_heads_as_detached() {
    // `git symbolic-ref` は `refs/heads/` の外も指せる（git 2.56.0 で確認）。一覧に行が
    // 無いので、行を持たない点で detached と同じに扱う（`RepoReader::branches`）。
    //
    // **target と同じ名前のローカルブランチも置く**（`git branch refs/remotes/origin/main`
    // は `refs/heads/refs/remotes/origin/main` を作る。git 2.56.0 で確認）。行は名前で
    // 決めるので、`refs/heads/` を外せなかった target をそのまま名前として渡すと、
    // この行を HEAD と取り違える。
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    repo.git(&["branch", "refs/remotes/origin/main"]);
    repo.git(&["symbolic-ref", "HEAD", "refs/remotes/origin/main"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let list = reader.branches().unwrap();

    assert_eq!(list.head(), Head::Detached(first));
    assert_eq!(head_row_name(&list), None);
    assert!(
        list.branches()
            .iter()
            .any(|b| b.name == "refs/remotes/origin/main"),
        "取り違えうる行が一覧にありません"
    );
}

#[test]
fn branches_errors_when_the_head_branch_name_is_not_utf8() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    // git CLI では作れないので、packed-refs と HEAD を直接書く。ブランチに乗って
    // いるのに名前を落とすと detached と区別が付かないため、ここはエラーになる。
    repo.write_git_file(
        "packed-refs",
        &[
            b"# pack-refs with: peeled fully-peeled sorted \n".to_vec(),
            first.to_string().into_bytes(),
            b" refs/heads/".to_vec(),
            vec![0xff],
            b"\n".to_vec(),
        ]
        .concat(),
    );
    repo.write_git_file(
        "HEAD",
        &[b"ref: refs/heads/".to_vec(), vec![0xff], b"\n".to_vec()].concat(),
    );
    let reader = RepoReader::open(repo.path()).unwrap();

    let err = reader.branches().unwrap_err();

    assert!(
        matches!(err, GitReadError::NonUtf8Head),
        "非 UTF-8 のブランチ名を検出していません: {err:?}"
    );
}

#[test]
fn branches_errors_when_the_head_branch_does_not_point_at_a_commit() {
    // peel できない行は落とすが、HEAD の行を落とすと「ブランチに居るのに HEAD の行が
    // 無い」が、壊れたリポジトリで黙って届く（02 の「head」）。
    let repo = TestRepo::init();
    repo.commit("first");
    let tree = repo.rev_parse("HEAD^{tree}");
    repo.write_git_file("refs/heads/topic", format!("{tree}\n").as_bytes());

    // **HEAD でない行は黙って落とす**（エラーにするのは HEAD の行だけ）。
    let list = RepoReader::open(repo.path()).unwrap().branches().unwrap();
    assert_eq!(head_row_name(&list), Some("main"));
    assert_eq!(list.branches().len(), 1);

    repo.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]);

    let err = RepoReader::open(repo.path())
        .unwrap()
        .branches()
        .unwrap_err();
    assert!(matches!(err, GitReadError::Git(_)), "{err:?}");
}

#[test]
fn branches_follows_a_dangling_symbolic_chain_to_an_unborn_head() {
    // HEAD → `alias` → 無い ref。`find_reference("refs/heads/alias")` は在るので、
    // 連鎖を辿らずに判別すると peel で落ちて読み取りごと失われる（`repo.head()` は
    // unborn と答えていた）。**`Branch` を「target の ref が在るか」で決める形も
    // ここで落ちる** —— 判別は一覧の行から決める（02 の「head」）。
    let repo = TestRepo::init();
    repo.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/missing"]);
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/alias"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let list = reader.branches().unwrap();

    // 名前は連鎖を辿った先。git も `On branch missing` と読む（git 2.56.0 で確認）。
    assert_eq!(list.head(), Head::Unborn("missing"));
    assert_eq!(head_row_name(&list), None);
}

/// 本文付きのメッセージを持つコミットが 1 つあるリポジトリ。
///
/// `TestRepo::commit` は summary しか付けられないので amend で書き換える。
/// メッセージ全文を読む `head_message` のテストで使う。
fn repo_with_a_body() -> TestRepo {
    let repo = TestRepo::init();
    repo.commit("subject");
    repo.git(&["commit", "--amend", "-q", "-m", WHOLE_MESSAGE]);
    repo
}

/// `repo_with_a_body` が作るメッセージ全文。
const WHOLE_MESSAGE: &str = "subject\n\nbody 1\nbody 2";

#[test]
fn head_message_reports_the_whole_message_of_head() {
    // amend の初期値に使う。summary だけだと、本文のあるコミットを amend したときに
    // 本文が消える（01 の「commit」）。
    let repo = repo_with_a_body();
    let reader = RepoReader::open(repo.path()).unwrap();

    assert_eq!(
        reader.head_message().unwrap().as_deref(),
        Some(WHOLE_MESSAGE)
    );
}

#[test]
fn head_message_follows_head_instead_of_a_branch_name() {
    // detached でも読める。ブランチ名を経由すると detached で読めなくなる。
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.commit("second");
    repo.git(&["checkout", "-q", &first.to_string()]);
    let reader = RepoReader::open(repo.path()).unwrap();

    assert_eq!(reader.head_message().unwrap().as_deref(), Some("first"));
}

#[test]
fn head_message_is_none_without_any_commit() {
    // 「読めなかった」と「amend する相手がいない」は上位の案内が違うので、
    // unborn を `Err` に畳まない（02 の「スレッド」）。
    let repo = TestRepo::init();
    let reader = RepoReader::open(repo.path()).unwrap();

    assert_eq!(reader.head_message().unwrap(), None);
}

// ---- ログ列挙 ----

/// ページの Oid だけを取り出す。
fn oids(page: &LogPage) -> Vec<Oid> {
    page.commits.iter().map(|c| c.oid).collect()
}

#[test]
fn log_pages_through_a_linear_history() {
    let repo = TestRepo::init();
    let commits: Vec<Oid> = (0..5).map(|i| repo.commit(&format!("c{i}"))).collect();
    let reader = RepoReader::open(repo.path()).unwrap();
    let mut session = reader.log().unwrap();

    let first = session.next_page(2).unwrap();
    let second = session.next_page(2).unwrap();
    let third = session.next_page(2).unwrap();

    assert_eq!(oids(&first), [commits[4], commits[3]]);
    assert!(!first.done);
    assert_eq!(oids(&second), [commits[2], commits[1]]);
    assert!(!second.done);
    assert_eq!(oids(&third), [commits[0]]);
    assert!(third.done);
}

#[test]
fn log_is_done_when_the_page_ends_exactly_at_the_last_commit() {
    let repo = TestRepo::init();
    repo.commit("first");
    repo.commit("second");
    let reader = RepoReader::open(repo.path()).unwrap();
    let mut session = reader.log().unwrap();

    let page = session.next_page(2).unwrap();

    // 先読みしないとここが `false` になり、空のページをもう 1 回読むことになる。
    assert_eq!(page.commits.len(), 2);
    assert!(
        page.done,
        "ちょうど n 件で終わったのに done が立っていません"
    );
    // それでも続きを求められたら空を返す。
    let after = session.next_page(2).unwrap();
    assert!(after.commits.is_empty());
    assert!(after.done);
}

#[test]
fn log_on_an_unborn_repository_is_empty() {
    // HEAD は `head_detached()` が真のときだけ push する。無条件に `push_head` を
    // 呼ぶと、ここで解決できずに起動直後の空リポジトリでログの読み込みが失敗する。
    let repo = TestRepo::init();
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    assert!(page.commits.is_empty());
    assert!(page.done);
}

#[test]
fn log_includes_commits_on_other_branches() {
    let repo = TestRepo::init();
    let base = repo.commit("base");
    repo.git(&["checkout", "-b", "feature"]);
    let feature = repo.commit("feature");
    repo.git(&["checkout", "main"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    // HEAD から辿れない行もグラフに出す。
    assert_eq!(oids(&page), [feature, base]);
}

#[test]
fn log_includes_remote_tracking_branches() {
    let repo = TestRepo::init();
    let base = repo.commit("base");
    repo.git(&["checkout", "-b", "ahead"]);
    let remote_only = repo.commit("remote only");
    repo.git(&["checkout", "main"]);
    // ローカルブランチは消し、リモート追跡 ref だけが指す状態にする。
    repo.git(&[
        "update-ref",
        "refs/remotes/origin/main",
        &remote_only.to_string(),
    ]);
    repo.git(&["branch", "-D", "ahead"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    // `{origin/main}` のラベルを載せる行が無くならないよう refs/remotes/* も push する。
    assert_eq!(oids(&page), [remote_only, base]);
}

#[test]
fn log_includes_tagged_commits() {
    let repo = TestRepo::init();
    let base = repo.commit("base");
    repo.git(&["checkout", "-b", "tagged"]);
    let tagged = repo.commit("tagged");
    repo.git(&["tag", "-a", "v1", "-m", "annotated"]);
    repo.git(&["checkout", "main"]);
    repo.git(&["branch", "-D", "tagged"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    assert_eq!(oids(&page), [tagged, base]);
}

#[test]
fn log_survives_a_tag_that_cannot_be_peeled_to_a_commit() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    // tree を指すタグ。単体の `push_ref` だと列挙全体が失敗する。
    repo.git(&["tag", "treetag", "HEAD^{tree}"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    assert_eq!(oids(&page), [first]);
}

#[test]
fn log_includes_a_detached_head() {
    let repo = TestRepo::init();
    let base = repo.commit("base");
    repo.git(&["checkout", "--detach"]);
    let detached = repo.commit("detached");
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    // どのブランチからも辿れないので、`head_detached()` の分岐が無いと消える。
    assert_eq!(oids(&page), [detached, base]);
}

#[test]
fn log_reports_parents_of_a_merge_commit() {
    let repo = TestRepo::init();
    let base = repo.commit("base");
    repo.git(&["checkout", "-b", "side"]);
    let side = repo.commit_file("side.txt", "side");
    repo.git(&["checkout", "main"]);
    let main = repo.commit_file("main.txt", "main");
    repo.git(&["merge", "--no-ff", "-m", "merge", "side"]);
    let merge = repo.head_oid();
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    // 祖先関係の無い main / side の順序は日時で決まる（`TestRepo` の固定クロック）。
    assert_eq!(oids(&page), [merge, main, side, base]);
    // 第 1 親が現在のブランチ側。`graph` のレーン継承がこの順に依存する（06）。
    assert_eq!(page.commits[0].parents, [main, side]);
}

#[test]
fn log_keeps_a_non_utf8_summary_instead_of_dropping_the_commit() {
    let repo = TestRepo::init();
    // 0xff は UTF-8 として不正。表示にしか使わない文字列は lossy で残す。
    let oid = repo.commit_raw_message(b"broken \xff summary\n");
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    assert_eq!(oids(&page), [oid]);
    assert_eq!(page.commits[0].summary, "broken \u{fffd} summary");
}

#[test]
fn log_reports_the_author_and_time() {
    let repo = TestRepo::init();
    repo.commit("first");
    let expected_time: i64 = repo
        .git(&["show", "-s", "--format=%at", "HEAD"])
        .parse()
        .unwrap();
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    let commit = &page.commits[0];
    assert_eq!(commit.summary, "first");
    assert_eq!(commit.author.name, "mewgit test");
    assert_eq!(commit.author.email, "test@example.invalid");
    assert_eq!(commit.time, expected_time);
}

#[test]
fn log_orders_by_committer_time_while_reporting_author_time() {
    let repo = TestRepo::init();
    let base = repo.commit("base");
    repo.git(&["checkout", "-b", "side"]);
    repo.commit_file("side.txt", "side");
    // author 日時だけを未来にずらす。committer 日時は `TestRepo` の固定クロックのまま。
    repo.git(&[
        "commit",
        "--amend",
        "--no-edit",
        "--date",
        "1800000000 +0000",
    ]);
    let side = repo.head_oid();
    repo.git(&["checkout", "main"]);
    let main = repo.commit_file("main.txt", "main");
    let reader = RepoReader::open(repo.path()).unwrap();

    let page = reader.log().unwrap().next_page(10).unwrap();

    // 並びは `Sort::TIME` = committer 日時で決まる。
    assert_eq!(oids(&page), [main, side, base]);
    // 一方 `Commit::time` は author 日時なので、行の並びとは逆転しうる（`git log` と同じ）。
    assert_eq!(page.commits[1].time, 1_800_000_000);
    assert!(
        page.commits[0].time < page.commits[1].time,
        "author 日時が並び順どおりになっており、逆転のケースを踏めていません"
    );
}

#[test]
fn commit_detail_reports_the_author_and_committer_separately() {
    let repo = TestRepo::init();
    repo.commit("first");
    // author 日時だけを別のタイムゾーンにずらす。committer は `TestRepo` の
    // 固定クロック（+0000）のまま。
    repo.git(&[
        "commit",
        "--amend",
        "--no-edit",
        "-q",
        "--date",
        "1700000000 +0900",
    ]);
    let oid = repo.head_oid();
    let reader = RepoReader::open(repo.path()).unwrap();

    let detail = reader.commit_detail(oid).unwrap();

    assert_eq!(detail.author.name, "mewgit test");
    assert_eq!(detail.author.email, "test@example.invalid");
    assert_eq!(detail.author_time.seconds, 1_700_000_000);
    // コミットに刻まれたオフセットをそのまま出す（`git show` と同じ）。
    assert_eq!(detail.author_time.offset_minutes, 540);
    assert_eq!(detail.committer.name, "mewgit test");
    assert_eq!(detail.committer_time.offset_minutes, 0);
    assert_ne!(detail.author_time.seconds, detail.committer_time.seconds);
}

#[test]
fn commit_detail_reports_the_parents_of_a_merge() {
    let repo = TestRepo::init();
    let base = repo.commit("base");
    repo.git(&["checkout", "-b", "side"]);
    let side = repo.commit_file("side.txt", "side");
    repo.git(&["checkout", "main"]);
    let main = repo.commit_file("main.txt", "main");
    repo.git(&["merge", "--no-ff", "-m", "merge side", "side"]);
    let merge = repo.head_oid();
    let reader = RepoReader::open(repo.path()).unwrap();

    let detail = reader.commit_detail(merge).unwrap();

    assert_eq!(detail.parents, [main, side]);
    assert!(reader.commit_detail(base).unwrap().parents.is_empty());
}

#[test]
fn commit_detail_keeps_a_non_utf8_message() {
    let repo = TestRepo::init();
    // 表示にしか使わない文字列は lossy で残す（02 の「非 UTF-8 の扱い」）。
    let oid = repo.commit_raw_message(b"broken \xff message\n");
    let reader = RepoReader::open(repo.path()).unwrap();

    let detail = reader.commit_detail(oid).unwrap();

    assert_eq!(detail.message, "broken \u{fffd} message");
}

#[test]
fn commit_detail_fails_for_an_oid_that_is_not_in_the_repository() {
    let repo = TestRepo::init();
    repo.commit("first");
    let reader = RepoReader::open(repo.path()).unwrap();

    let err = reader
        .commit_detail(parse_oid("0000000000000000000000000000000000000001").unwrap())
        .unwrap_err();

    assert!(
        matches!(err, GitReadError::Git(_)),
        "予期しないエラーです: {err:?}"
    );
}

#[test]
fn branches_lists_local_branches_by_name_with_the_head_marked() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.git(&["branch", "topic"]);
    repo.git(&["branch", "another"]);
    // `/` を含む名前も落とさない（列挙の絞り込みが `refs/heads/*` なので）。
    repo.git(&["branch", "feat/nested"]);

    let reader = RepoReader::open(repo.path()).unwrap();
    let list = reader.branches().unwrap();
    let branches = list.branches();

    // git2 の列挙順には依存しない。名前順に並べ替えて返す。
    let names: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["another", "feat/nested", "main", "topic"]);
    // HEAD の印は 1 本だけで、判別も同じ答えに乗る（02 の「head」）。
    assert_eq!(head_row_name(&list), Some("main"));
    assert!(matches!(list.head(), Head::Branch(b) if b.name == "main"));
    // HEAD の oid も行が運ぶ（02 の「head」）。
    assert!(branches.iter().all(|b| b.oid == first));
    // upstream が無ければ ahead / behind は出さない。
    assert!(branches.iter().all(|b| b.upstream.is_none()));
}

#[test]
fn branches_list_a_symbolic_branch_like_git_branch() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    // `git branch` は `alias -> main` を 1 行として並べ、`git log --decorate` は
    // `(HEAD -> main, alias)` と両方を出す（git 2.56.0 で確認）。グラフのラベルも
    // この一覧から引くので、どちらにも出る（02 の「refs とラベル」）。
    repo.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/main"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let list = reader.branches().unwrap();

    let rows: Vec<(&str, Oid)> = list
        .branches()
        .iter()
        .map(|b| (b.name.as_str(), b.oid))
        .collect();
    assert_eq!(rows, [("alias", first), ("main", first)]);
    assert_eq!(head_row_name(&list), Some("main"));
}

#[test]
fn branches_error_on_a_head_whose_symbolic_chain_loops() {
    let repo = TestRepo::init();
    repo.commit("first");
    // git も `git branch` が `failed to resolve HEAD` で落ちる（git 2.56.0 で確認）。
    repo.git(&["symbolic-ref", "refs/heads/a", "refs/heads/b"]);
    repo.git(&["symbolic-ref", "refs/heads/b", "refs/heads/a"]);
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/a"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let result = reader.branches();

    assert!(result.is_err(), "輪になった連鎖が通りました: {result:?}");
}

#[test]
fn branches_read_the_tracking_config_of_where_a_symbolic_head_points() {
    let repo = TestRepo::init();
    repo.commit("first");
    repo.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/main"]);
    repo.git(&["switch", "-q", "alias"]);
    // `git push -u origin alias` は `alias -> main` として送り、`branch.main.*` を書く
    // （git 2.56.0 で確認）。HEAD の行がそれを読む。
    repo.set_upstream_config("main", "origin", "main");
    let reader = RepoReader::open(repo.path()).unwrap();

    let list = reader.branches().unwrap();

    let head = list.head().branch().expect("HEAD の行がありません");
    assert_eq!(
        head.upstream_config,
        Some(UpstreamConfig {
            remote: "origin".to_string(),
            merge: "refs/heads/main".to_string(),
        })
    );
}

#[test]
fn branches_stop_following_the_head_where_the_chain_leaves_refs_heads() {
    let repo = TestRepo::init();
    let first = repo.commit("first");
    repo.git(&["update-ref", "refs/remotes/origin/main", &first.to_string()]);
    repo.git(&[
        "symbolic-ref",
        "refs/heads/alias",
        "refs/remotes/origin/main",
    ]);
    repo.git(&["symbolic-ref", "HEAD", "refs/heads/alias"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let list = reader.branches().unwrap();

    // `refs/heads/` の外までは辿らず、`alias` の行のまま（02 の「head」の表）。辿ると
    // 行の無い名前になって `Detached` に落ちる。
    assert_eq!(head_row_name(&list), Some("alias"));
}

#[test]
fn branches_follow_a_head_on_a_symbolic_branch_to_where_it_points() {
    let repo = TestRepo::init();
    repo.commit("first");
    repo.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/main"]);
    repo.git(&["branch", "side"]);
    repo.git(&["switch", "-q", "side"]);
    // `.git/HEAD` は `ref: refs/heads/alias` になるが、git は `On branch main` と読み、
    // `git branch` も `* main` を出す（git 2.56.0 で確認）。
    repo.git(&["switch", "-q", "alias"]);
    assert_eq!(
        fs::read_to_string(repo.path().join(".git/HEAD")).unwrap(),
        "ref: refs/heads/alias\n"
    );
    let reader = RepoReader::open(repo.path()).unwrap();

    let list = reader.branches().unwrap();

    // 1 段で止めると `alias` の行が HEAD になる。
    assert_eq!(head_row_name(&list), Some("main"));
    assert!(matches!(list.head(), Head::Branch(b) if b.name == "main"));
}

#[test]
fn branches_reports_the_upstream_and_how_far_it_diverged() {
    let repo = TestRepo::init();
    repo.commit("first");
    track_origin_main(&repo);
    let base = repo.head_oid();
    repo.git(&["update-ref", "refs/remotes/origin/main", &base.to_string()]);
    // ローカルだけを 2 つ進める。
    repo.commit("second");
    repo.commit("third");

    let reader = RepoReader::open(repo.path()).unwrap();
    let list = reader.branches().unwrap();
    let branches = list.branches();

    let main = branches.iter().find(|b| b.name == "main").unwrap();
    // 名前と、force push の lease に渡す位置。**位置はローカルの先端ではなく
    // 追跡 ref のもの**（01）。
    assert_eq!(
        main.upstream,
        Some(Upstream {
            name: "origin/main".to_string(),
            oid: base,
            inclusion: Inclusion::Included,
        })
    );
    assert_eq!((main.ahead, main.behind), (2, 0));
    // push の行き先は短縮名ではなく設定から取る（02）。
    assert_eq!(
        main.upstream_config,
        Some(UpstreamConfig {
            remote: "origin".to_string(),
            merge: "refs/heads/main".to_string(),
        })
    );
}

/// `name` の行の ahead / behind と、追跡 ref の先端を取り込んでいるか。
fn inclusion_of(repo: &TestRepo, name: &str) -> (usize, usize, Option<Inclusion>) {
    let reader = RepoReader::open(repo.path()).unwrap();
    let list = reader.branches().unwrap();
    let branch = list.branches().iter().find(|b| b.name == name).unwrap();
    (
        branch.ahead,
        branch.behind,
        branch.upstream.as_ref().map(|upstream| upstream.inclusion),
    )
}

/// `origin` を登録し、`main` がそれを追跡する設定を書く。追跡 ref は作らない。
///
/// libgit2 の `upstream()` は `branch.<name>.remote` が指すリモートが `.git/config`
/// に無いと `NotFound` になるので、追跡先を読むテストは登録まで要る。
fn track_origin_main(repo: &TestRepo) {
    repo.git(&["remote", "add", "origin", "https://example.invalid/x.git"]);
    repo.set_upstream_config("main", "origin", "main");
}

/// 追跡設定付きで `first` / `second` を積み、`second` を push した形（追跡 ref が
/// `second` を指す）。`second` の Oid を返す。
fn pushed_main() -> (TestRepo, Oid) {
    let repo = TestRepo::init();
    repo.commit("first");
    track_origin_main(&repo);
    let pushed = repo.commit("second");
    repo.git(&[
        "update-ref",
        "refs/remotes/origin/main",
        &pushed.to_string(),
    ]);
    (repo, pushed)
}

#[test]
fn branches_tells_whether_the_head_includes_its_upstream() {
    // ahead / behind ではどちらも `0 / n` や `1 / n` になる形を、ブランチの reflog で
    // 見分ける（02 の「ブランチ一覧」の `inclusion`、01 の「force push」の表）。問いは
    // git の `--force-if-includes` と同じ。
    let (repo, pushed) = pushed_main();
    // 同期している形は reflog を読まずに取り込み済み。
    assert_eq!(
        inclusion_of(&repo, "main"),
        (0, 0, Some(Inclusion::Included))
    );

    // push した先端から 1 つ戻す。先端は main が一度指していたので reflog から辿り着ける。
    repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
    assert_eq!(
        inclusion_of(&repo, "main"),
        (0, 1, Some(Inclusion::Included))
    );

    // 他人の push を fetch で取っただけの形。追跡 ref の先端に main の reflog から辿り
    // 着けない。
    let tree = format!("{pushed}^{{tree}}");
    let theirs = repo.git(&[
        "commit-tree",
        &tree,
        "-p",
        &pushed.to_string(),
        "-m",
        "theirs",
    ]);
    repo.git(&["update-ref", "refs/remotes/origin/main", theirs.trim()]);
    assert_eq!(
        inclusion_of(&repo, "main"),
        (0, 2, Some(Inclusion::NotIncluded))
    );

    // **ahead が 1 以上でも同じ**（diverged。元は ahead 0 だけを見ていて、ここは force が
    // 通っていた）。
    repo.commit("mine");
    assert_eq!(
        inclusion_of(&repo, "main"),
        (1, 2, Some(Inclusion::NotIncluded))
    );

    // **一致ではなく祖先でも辿り着ける。** 他人の push を merge で取り込んでから merge を
    // 捨てた形 —— reflog の項目（merge コミット）は追跡 ref の先端の子孫で、先端そのものは
    // 一度も main の値になっていない。
    repo.git(&["merge", "-q", "-s", "ours", "--no-edit", theirs.trim()]);
    repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
    assert_eq!(
        inclusion_of(&repo, "main"),
        (1, 2, Some(Inclusion::Included))
    );
}

#[test]
fn branches_counts_an_amend_after_the_push_as_including_its_upstream() {
    // push のあとの amend は diverged（1 / 1）だが、追跡 ref の先端を main が一度指して
    // いた（push した位置）ので取り込み済み（01 の「force push」の表）。
    let (repo, _) = pushed_main();
    repo.git(&["commit", "-q", "--amend", "-m", "second again"]);
    assert_eq!(
        inclusion_of(&repo, "main"),
        (1, 1, Some(Inclusion::Included))
    );
}

#[test]
fn branches_ignores_what_the_branch_held_before_the_last_fetch() {
    // **git と同じ打ち切り。** 追跡 ref が最後に動いた（fetch した）時刻より古い項目は、
    // 最初の 1 つまでしか見ない。見ないと、fetch より前に取り込んで捨てた子孫から辿り
    // 着いてしまい、他人が force push で戻した先端の上を消す force が通る（git は
    // `remote ref updated since checkout` で断る。`/code-review` が再現した形）。
    let (repo, pushed) = pushed_main();
    let tree = format!("{pushed}^{{tree}}");
    let theirs_c = repo.git(&["commit-tree", &tree, "-p", &pushed.to_string(), "-m", "C"]);
    let theirs_c = theirs_c.trim();
    let theirs_d = repo.git(&["commit-tree", &tree, "-p", theirs_c, "-m", "D"]);
    let theirs_d = theirs_d.trim();
    // 他人が C と D を push し、fetch して早送りで取り込んだ。
    repo.git(&["update-ref", "refs/remotes/origin/main", theirs_d]);
    repo.git(&["merge", "-q", "--ff-only", theirs_d]);
    // 取り込んだ 2 つを捨てた。
    repo.git(&["reset", "-q", "--hard", &pushed.to_string()]);
    // 他人が force push で C に戻し、fetch した。D（main の reflog に在る）は C の子孫。
    repo.git(&["update-ref", "refs/remotes/origin/main", theirs_c]);

    assert_eq!(
        inclusion_of(&repo, "main"),
        (0, 1, Some(Inclusion::NotIncluded))
    );
}

#[test]
fn branches_checks_the_inclusion_only_on_the_head_row() {
    // 読み手は `P`（HEAD のブランチを push する）だけ。ほかの行で reflog を読むと、
    // fetch のあとに遅れている行の数だけ読む（02）。
    let (repo, _) = pushed_main();
    // `second` を一度指してから 1 つ戻した（HEAD にすれば取り込み済みになる形）。
    repo.git(&["branch", "other"]);
    repo.git(&["branch", "-f", "other", "HEAD~1"]);
    repo.set_upstream_config("other", "origin", "main");

    assert_eq!(
        inclusion_of(&repo, "other"),
        (0, 1, Some(Inclusion::Unchecked))
    );
    // 同じ形の HEAD の行は確かめる（入力が効いている証拠）。
    repo.git(&["switch", "-q", "other"]);
    assert_eq!(
        inclusion_of(&repo, "other"),
        (0, 1, Some(Inclusion::Included))
    );
}

#[test]
fn branches_does_not_create_a_missing_reflog() {
    // reflog のファイルが一度も作られていない形は、取り込んでいないものとして断る側へ
    // 倒す。**読み取りがファイルを作らない**（02 の「reflog の読み方」）。
    let (repo, _) = pushed_main();
    let logs = repo.drop_reflogs();
    repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
    assert!(
        !logs.join("refs/heads/main").exists(),
        "fixture に reflog が在ります"
    );

    assert_eq!(
        inclusion_of(&repo, "main"),
        (0, 1, Some(Inclusion::NotIncluded))
    );
    assert!(
        !logs.join("refs/heads/main").exists(),
        "読み取りが reflog のファイルを作りました"
    );
}

#[test]
fn branches_keeps_a_branch_whose_upstream_ref_is_gone() {
    // 設定はあるが追跡 ref が消えている（`fetch --prune` のあと）。`upstream()` は
    // 未設定と同じ `NotFound` を返すので、どちらも「比べる相手がいない」に畳む（02）。
    let repo = TestRepo::init();
    repo.commit("first");
    track_origin_main(&repo);

    let reader = RepoReader::open(repo.path()).unwrap();
    let list = reader.branches().unwrap();
    let branches = list.branches();

    // 一覧ごと `Err` にしない。
    let main = branches.iter().find(|b| b.name == "main").unwrap();
    // **名前も位置も無い。** 比べる相手を知らないので force push は断る（01）。
    assert_eq!(main.upstream, None);
    assert_eq!((main.ahead, main.behind), (0, 0));
    // **追跡設定のほうは残る。** ここが `None` に落ちると、`fetch --prune` のあとに
    // `P` を押しただけで「追跡先が無い」と読まれ、別のリモートへ向け替わる（02）。
    assert_eq!(
        main.upstream_config,
        Some(UpstreamConfig {
            remote: "origin".to_string(),
            merge: "refs/heads/main".to_string(),
        })
    );
}

#[test]
fn branches_reads_the_push_remote_before_the_push_default() {
    // git の push はこの 2 つを追跡設定より先に見る（01 の「push の行き先」）。
    // `pushRemote` が勝ち、無いブランチは `pushDefault` に落ちる（01 の表の H / B）。
    let repo = TestRepo::init();
    repo.commit("first");
    repo.git(&["branch", "topic"]);
    repo.git(&["config", "remote.pushDefault", "up"]);
    repo.git(&["config", "branch.topic.pushRemote", "fork"]);

    let reader = RepoReader::open(repo.path()).unwrap();
    let list = reader.branches().unwrap();
    let branches = list.branches();

    let push_remote = |name: &str| {
        branches
            .iter()
            .find(|b| b.name == name)
            .unwrap()
            .push_remote
            .clone()
    };
    assert_eq!(push_remote("topic").as_deref(), Some("fork"));
    assert_eq!(push_remote("main").as_deref(), Some("up"));
}

#[test]
fn branches_has_no_push_remote_when_neither_is_configured() {
    // 追跡設定はあっても、push 先の設定が無ければ `None`（fetch の規則は畳まない。02）。
    let repo = TestRepo::init();
    repo.commit("first");
    repo.set_upstream_config("main", "origin", "main");

    let reader = RepoReader::open(repo.path()).unwrap();
    let list = reader.branches().unwrap();
    let branches = list.branches();

    let main = branches.iter().find(|b| b.name == "main").unwrap();
    assert_eq!(main.push_remote, None);
}

#[test]
fn branches_survives_a_broken_tracking_ref() {
    // 中断した fetch のあとなど、追跡 ref が存在しないオブジェクトを指すことがある。
    // **その 1 本のために一覧全体を失わない**（他のブランチはどれも読めている）。
    let repo = TestRepo::init();
    repo.commit("first");
    repo.git(&["branch", "topic"]);
    track_origin_main(&repo);
    // まず正しい追跡 ref を作り（ディレクトリもここでできる）、中身をどのオブジェクトも
    // 指さない oid に書き換える。`update-ref` は存在を検査するのでファイルを直に書く。
    let oid = repo.head_oid().to_string();
    repo.git(&["update-ref", "refs/remotes/origin/main", &oid]);
    repo.write_git_file(
        "refs/remotes/origin/main",
        b"0000000000000000000000000000000000000001\n",
    );

    let reader = RepoReader::open(repo.path()).unwrap();
    let list = reader.branches().unwrap();
    let branches = list.branches();

    let names: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["main", "topic"]);
    // 比べる相手が引けないので ahead / behind は出さない。
    let main = branches.iter().find(|b| b.name == "main").unwrap();
    // **名前も位置も無い。** 比べる相手を知らないので force push は断る（01）。
    assert_eq!(main.upstream, None);
    assert_eq!((main.ahead, main.behind), (0, 0));
}

#[test]
fn branches_drops_a_non_utf8_name() {
    let repo = TestRepo::init();
    repo.commit("first");
    let oid = repo.head_oid().to_string();
    // **loose ref としては作れない。** ref 名がそのままファイル名になるので、macOS の
    // APFS が `Illegal byte sequence` で弾く（非 UTF-8 のパスを index にだけ入れるのと
    // 同じ制約。`.claude/rules/testing.md`）。`packed-refs` は 1 つのファイルの中身なので通る。
    let mut packed = b"# pack-refs with: peeled fully-peeled sorted \n".to_vec();
    packed.extend_from_slice(oid.as_bytes());
    packed.extend_from_slice(b" refs/heads/\xff\xfe\n");
    repo.write_git_file("packed-refs", &packed);

    let reader = RepoReader::open(repo.path()).unwrap();
    let list = reader.branches().unwrap();
    let branches = list.branches();

    // 識別子として使えないので落とす。残すと切替も削除もできない行が出る（02）。
    let names: Vec<&str> = branches.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["main"]);
}

#[test]
fn branches_is_empty_the_head_unborn_and_refs_readable_before_the_first_commit() {
    // unborn HEAD ではブランチの ref がまだ無い。**`Err` ではない。** 名前は HEAD の
    // symbolic target から取る。
    let repo = TestRepo::init();

    let reader = RepoReader::open(repo.path()).unwrap();

    let list = reader.branches().unwrap();
    assert_eq!(list.head(), Head::Unborn("main"));
    assert!(list.branches().is_empty());
    // ref の索引も同じく `Err` にしない。HEAD を解決しにいくと unborn で落ちる。
    reader.refs().unwrap();
}

// ---- 進行中操作（02 の「進行中操作の検出」）。表の実測を実物の git で踏む。

/// **`status()` から読む**（`WorktreeSnapshot.progress`）。検出の関数を直に呼ぶと、
/// `status` がどの gitdir を渡しているかを誰も見ない。
fn progress_of(path: &std::path::Path) -> Option<InProgressOp> {
    RepoReader::open(path).unwrap().status().unwrap().progress
}

fn step(current: usize, total: usize) -> Option<Step> {
    Some(Step { current, total })
}

#[test]
fn a_stopped_rebase_reports_its_step() {
    // `-i` を付けない rebase。`rebase-merge/interactive` は付けなくても作られる
    // ので、`-i` の有無は持たない（02 の実測）。
    let (repo, _, _) = TestRepo::diverged();
    repo.git(&["switch", "side"]);
    assert!(!repo.try_git(&["rebase", "main"]));

    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::Rebase {
            step: step(1, 2),
            branch: Some("side".to_string()),
            refused_reword: None,
        })
    );
}

#[test]
fn refused_reword_does_not_create_a_missing_head_reflog() {
    // `core.logAllRefUpdates=false` で `logs/HEAD` が無い形。**見分けの読み取りが作らない**
    // （02 の「reflog の読み方」）。載せ直した形（HEAD が X と別のコミットで、メッセージと
    // author が X と同じ）を手で置くので、見分けは reflog を読むところまで届く。
    let repo = TestRepo::init();
    let x = repo.commit("x").to_string();
    repo.git(&["commit", "-q", "--allow-empty", "-C", &x]);
    let head = repo.head_oid();
    let logs = repo.drop_reflogs();
    let rebase_dir = repo.path().join(".git/rebase-merge");
    fs::create_dir(&rebase_dir).unwrap();
    fs::write(rebase_dir.join("done"), format!("reword {x} x\n")).unwrap();
    fs::write(reword_message_path(&rebase_dir, &x), "new\n").unwrap();
    assert!(!logs.join("HEAD").exists(), "fixture に reflog が在ります");

    let reader = RepoReader::open(repo.path()).unwrap();
    assert_eq!(reader.refused_reword(), None);
    assert!(
        !logs.join("HEAD").exists(),
        "読み取りが HEAD の reflog のファイルを作りました"
    );

    // reflog が在れば、同じ形を見分ける。
    let zero = "0".repeat(head.to_string().len());
    fs::create_dir(&logs).unwrap();
    fs::write(
        logs.join("HEAD"),
        format!("{zero} {head} t <t@t> 0 +0000\trebase (reword): x\n"),
    )
    .unwrap();
    assert_eq!(reader.refused_reword(), Some(RefusedReword { head }));
}

#[test]
fn a_stopped_apply_backend_rebase_is_a_rebase() {
    let (repo, _, _) = TestRepo::diverged();
    repo.git(&["switch", "side"]);
    assert!(!repo.try_git(&["rebase", "--apply", "main"]));

    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::Rebase {
            step: step(1, 2),
            branch: Some("side".to_string()),
            refused_reword: None,
        })
    );
}

#[test]
fn a_stopped_am_is_not_a_rebase() {
    // 同じ `rebase-apply/` を使うが、`git rebase --continue` は am の途中を断る。
    let (repo, first, _) = TestRepo::diverged();
    let patches = repo.path().parent().unwrap().join("patches");
    repo.git(&[
        "format-patch",
        "-q",
        "-1",
        &first.to_string(),
        "-o",
        patches.to_str().unwrap(),
    ]);
    let patch = fs::read_dir(&patches)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(!repo.try_git(&["am", "-3", patch.to_str().unwrap()]));

    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::Am { step: step(1, 1) })
    );
}

#[test]
fn a_stopped_cherry_pick_reports_the_commit() {
    let (repo, first, _) = TestRepo::diverged();
    assert!(!repo.try_git(&["cherry-pick", &first.to_string()]));

    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::CherryPick { oid: Some(first) })
    );
}

#[test]
fn a_cherry_pick_sequence_is_still_in_progress_after_committing_the_conflict() {
    // 解いて commit すると `CHERRY_PICK_HEAD` は消え、`sequencer/` だけが残る。
    // `git2::Repository::state()` はこの形を「無い」と読む（02）。
    let (repo, first, second) = TestRepo::diverged();
    assert!(!repo.try_git(&["cherry-pick", &first.to_string(), &second.to_string()]));
    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::CherryPick { oid: Some(first) })
    );
    repo.commit_file("f", "resolved");

    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::CherryPick { oid: None })
    );
}

#[test]
fn a_stopped_revert_reports_the_commit() {
    let (repo, first, _) = TestRepo::diverged();
    repo.git(&["switch", "side"]);
    repo.commit_file("f", "later");
    assert!(!repo.try_git(&["revert", "--no-edit", &first.to_string()]));

    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::Revert { oid: Some(first) })
    );
}

#[test]
fn a_revert_sequence_stopped_on_an_empty_one_is_still_in_progress() {
    // 複数の revert は途中が空だと `REVERT_HEAD` を残さず、`sequencer/` だけで止まる
    // （03 の「複数のコミットの cherry-pick / revert」）。`m` の skip が届くには、これを
    // `Revert` と読む必要がある。
    let repo = TestRepo::init();
    repo.commit_file("base", "base");
    let undone = repo.commit_file("h", "hx");
    repo.git(&["revert", "--no-edit", &undone.to_string()]);
    let later = repo.commit_file("k", "ky");

    assert!(!repo.try_git(&[
        "revert",
        "--no-edit",
        &later.to_string(),
        &undone.to_string(),
    ]));

    // 狙った理由（途中が空）で止まったかを見る。コンフリクトなら `REVERT_HEAD` が残る。
    assert!(!repo.path().join(".git/REVERT_HEAD").exists());
    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::Revert { oid: None })
    );
}

#[test]
fn a_linked_worktree_reads_its_own_state() {
    // linked worktree の `MERGE_HEAD` は `.git/worktrees/<name>/` に置かれる。
    // `workdir/.git` を決め打ちすると、どちらのワークツリーからも読み違える。
    let (repo, _, second) = TestRepo::diverged();
    let linked = repo.path().parent().unwrap().join("linked");
    repo.git(&[
        "worktree",
        "add",
        "-b",
        "wt",
        linked.to_str().unwrap(),
        "main",
    ]);
    assert!(!repo.try_git(&["-C", linked.to_str().unwrap(), "merge", "side"]));

    assert_eq!(
        progress_of(&linked),
        Some(InProgressOp::Merge { oid: second })
    );
    assert_eq!(progress_of(repo.path()), None);
}

// --- stash 一覧（02 の「stash 一覧」）---------------------------------------------

#[test]
fn stashes_is_empty_before_anything_is_stashed() {
    // `refs/stash` が無い形。**`Err` にしない** —— stash を 1 度もしていない
    // リポジトリのほうが普通で、そこで Stash ペインを失敗にすると毎回赤くなる。
    // **読み取りが `logs/refs/stash` を作らない**（02 の「reflog の読み方」）。指紋は 2 秒
    // ごとに読むので、作れば必ず残る。
    let repo = TestRepo::init();
    repo.commit("first");
    let reader = RepoReader::open(repo.path()).unwrap();
    let log = repo.path().join(".git/logs/refs/stash");

    assert_eq!(reader.stashes().unwrap(), []);
    assert!(
        !log.exists(),
        "stash の一覧が reflog のファイルを作りました"
    );
    assert_eq!(reader.fingerprint().unwrap().stash, (None, 0));
    assert!(!log.exists(), "指紋が reflog のファイルを作りました");

    // ファイルができれば、同じ reader がそのまま読む。
    repo.write_worktree_file("file.txt", b"changed\n");
    repo.git(&["stash", "push", "-q"]);
    assert_eq!(reader.stashes().unwrap().len(), 1);
    assert_eq!(reader.fingerprint().unwrap().stash.1, 1);
}

#[test]
fn stashes_lists_the_newest_first_with_the_index_git_uses() {
    let repo = TestRepo::init();
    repo.commit("first");
    repo.write_worktree_file("file.txt", b"older\n");
    repo.git(&["stash", "push", "-q"]);
    repo.write_worktree_file("file.txt", b"newer\n");
    repo.git(&["stash", "push", "-q", "-m", "custom message"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let stashes = reader.stashes().unwrap();

    // index も oid も git の `stash@{n}` と同じもの（apply / drop にそのまま渡す）。
    let listed: Vec<_> = stashes
        .iter()
        .map(|stash| (stash.index, stash.oid, stash.message.as_str()))
        .collect();
    let first = repo.rev_parse("HEAD");
    assert_eq!(
        listed,
        [
            (0, repo.rev_parse("stash@{0}"), "On main: custom message"),
            (
                1,
                repo.rev_parse("stash@{1}"),
                format!("WIP on main: {} first", &first.to_string()[..7]).as_str()
            ),
        ]
    );
}

#[test]
fn stashes_follows_the_index_shift_after_a_drop() {
    // drop すると後ろの stash が 1 つずつ詰まる（git 2.55 で確認）。一覧は reflog を
    // 読み直すので、読み直せば git と同じ番号になる。
    let repo = TestRepo::init();
    repo.commit("first");
    for message in ["a", "b", "c"] {
        repo.write_worktree_file("file.txt", format!("{message}\n").as_bytes());
        repo.git(&["stash", "push", "-q", "-m", message]);
    }
    repo.git(&["stash", "drop", "-q", "stash@{1}"]);
    let reader = RepoReader::open(repo.path()).unwrap();

    let messages: Vec<_> = reader
        .stashes()
        .unwrap()
        .into_iter()
        .map(|stash| (stash.index, stash.message))
        .collect();
    assert_eq!(
        messages,
        [(0, "On main: c".to_string()), (1, "On main: a".to_string())]
    );
}

// ---- SHA-256 のリポジトリ（02 の「ID の形式」）。
// 全テストを SHA-256 で流すのは CI（`GIT_DEFAULT_HASH=sha256`）。ここは手元の
// 素の `cargo test` でも形式の取り違えが落ちるようにする。

#[test]
fn a_sha256_repository_is_read_with_full_length_ids() {
    let (repo, first, second) = TestRepo::init_sha256().diverge();
    assert_eq!(first.to_string().len(), 64, "fixture が SHA-256 ではない");
    repo.write_worktree_file("f", b"staged\n");
    repo.git(&["add", "f"]);
    repo.write_worktree_file("f", b"unstaged\n");
    repo.write_worktree_file("new", b"untracked\n");

    let reader = RepoReader::open(repo.path()).unwrap();
    let detail = reader.commit_detail(second).unwrap();
    assert_eq!(detail.parents, [first]);
    assert_eq!(reader.commit_files(second).unwrap().len(), 1);

    let status = reader.status().unwrap();
    assert_eq!(
        (
            status.staged.len(),
            status.unstaged.len(),
            status.untracked.len()
        ),
        (1, 1, 1)
    );
    // ハンク操作の守りは status と `path_stamp` の照合なので、揃わないと全部断られる。
    for (path, stamp) in &status.stamps {
        assert_eq!(*stamp, reader.path_stamp(path).unwrap(), "{path:?}");
    }
    let files = reader
        .diff(DiffTarget::IndexVsWorktree(Some("f".into())))
        .unwrap();
    assert_eq!(files[0].hunks.len(), 1);
}

#[test]
fn an_operation_in_progress_is_found_in_a_sha256_repository() {
    // 64 桁を SHA-1 と読むと「進行中は無い」に化け、書き込みの拒否（01）が外れる。
    let (repo, first, second) = TestRepo::init_sha256().diverge();
    assert!(!repo.try_git(&["cherry-pick", &first.to_string()]));
    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::CherryPick { oid: Some(first) })
    );
    repo.git(&["cherry-pick", "--abort"]);
    assert!(!repo.try_git(&["merge", "side"]));
    assert_eq!(
        progress_of(repo.path()),
        Some(InProgressOp::Merge { oid: second })
    );
}

#[test]
fn reading_never_writes_the_index_back() {
    // libgit2 2.0 の status と diff は、既定では stat の古い項目を直して index を書く。
    // 書くと git と `index.lock` を取り合い、指紋の index の mtime も動く。
    let repo = TestRepo::init();
    repo.commit_file("f", "one");
    let index = repo.path().join(".git/index");
    let snapshot = || {
        (
            fs::read(&index).unwrap(),
            fs::metadata(&index).unwrap().modified().unwrap(),
        )
    };
    let before = snapshot();
    // 中身は同じまま mtime だけ変える。
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    fs::File::options()
        .write(true)
        .open(repo.path().join("f"))
        .unwrap()
        .set_modified(old)
        .unwrap();

    let unchanged = |what: &str| {
        assert!(before == snapshot(), "{what} が index を書き戻した");
    };
    let reader = RepoReader::open(repo.path()).unwrap();
    assert!(reader.status().unwrap().unstaged.is_empty());
    unchanged("status");
    let diff = reader.diff(DiffTarget::IndexVsWorktree(None)).unwrap();
    assert!(diff.is_empty());
    unchanged("diff");
}
