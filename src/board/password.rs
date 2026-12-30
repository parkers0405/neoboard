//! Passwords admit new project members; they are never bearer credentials.
use super::*;
use axum::extract::Request;
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use serde::de::DeserializeOwned;
use std::{collections::VecDeque, num::NonZeroU32, time::Instant};
use tokio::sync::Semaphore;

const ROUNDS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
const MAX_PASSWORD_BYTES: usize = 1024;
const MAX_BODY_BYTES: usize = 8192; // includes JSON escape overhead
const JOIN_BURST: usize = 12;
const JOIN_WINDOW: Duration = Duration::from_secs(60);

// One budget for the whole daemon, regardless of project, socket or forwarding
// headers. Reserve a separate admin slot so public traffic cannot block rotation.
pub(super) struct Admission {
    joins: Arc<Semaphore>,
    admin: Arc<Semaphore>,
    recent: Mutex<VecDeque<Instant>>,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            joins: Arc::new(Semaphore::new(2)),
            admin: Arc::new(Semaphore::new(1)),
            recent: Mutex::default(),
        }
    }
}

fn busy() -> BoardError { BoardError(StatusCode::TOO_MANY_REQUESTS, "too many password requests; try again later".into()) }
fn denied() -> BoardError { BoardError(StatusCode::UNAUTHORIZED, "invalid project or password".into()) }

impl Admission {
    fn charge(&self, at: Instant) -> Result<()> {
        let mut recent = self.recent.lock().map_err(|_| busy())?;
        while recent.front().is_some_and(|t| at.duration_since(*t) >= JOIN_WINDOW) { recent.pop_front(); }
        if recent.len() == JOIN_BURST { return Err(busy()); }
        recent.push_back(at);
        Ok(())
    }
}

pub(super) fn routes() -> Router<Board> {
    Router::new()
        .route("/v1/admin/init-board", post(init))
        .route("/v1/admin/board-password", post(set))
        .route("/v1/admin/password-members", post(recover))
        .route("/v1/admin/recovery-role", post(set_role))
        .route("/v1/me/recovery", axum::routing::get(my_role))
        .route("/v1/join/password", post(join))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Setting {
    project: String,
    // Missing is an error; only an explicit JSON null disables the password.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    password: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Attempt { project: String, password: String }

async fn body<T: DeserializeOwned>(request: Request) -> Result<T> {
    let malformed = || invalid("invalid password request");
    let json = request.headers().get("content-type").and_then(|h| h.to_str().ok())
        .and_then(|mime| mime.split(';').next()).is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
    if !json { return Err(malformed()); }
    let bytes = tokio::time::timeout(Duration::from_secs(5), axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES))
        .await.map_err(|_| malformed())?.map_err(|_| malformed())?;
    // Never echo or trace serde diagnostics; they can quote client-supplied secrets.
    serde_json::from_slice(&bytes).map_err(|_| malformed())
}

fn valid_password(password: &str) -> bool { !password.is_empty() && password.len() <= MAX_PASSWORD_BYTES }

async fn init(State(board): State<Board>, request: Request) -> Result<StatusCode> {
    if digest(&bearer(request.headers())?) != board.admin_hash { return Err(unauthorized()); }
    let attempt: Attempt = body(request).await?;
    if !crate::valid_project(&attempt.project) || !valid_password(&attempt.password) {
        return Err(invalid("invalid project or password length"));
    }
    // Serialize admin KDFs; a simultaneous init can observe the winner's commit.
    let slot = tokio::time::timeout(Duration::from_secs(5), board.passwords.admin.clone().acquire_owned())
        .await.map_err(|_| busy())?.map_err(|_| busy())?;
    blocking(move || {
        let _slot = slot;
        board.init_board(attempt)
    }).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set(State(board): State<Board>, request: Request) -> Result<StatusCode> {
    if digest(&bearer(request.headers())?) != board.admin_hash { return Err(unauthorized()); }
    let slot = board.passwords.admin.clone().try_acquire_owned().map_err(|_| busy())?;
    let setting: Setting = body(request).await?;
    if !crate::valid_project(&setting.project) || setting.password.as_deref().is_some_and(|p| !valid_password(p)) {
        return Err(invalid("invalid project or password length"));
    }
    blocking(move || {
        let _slot = slot; // still held if client disconnects during spawn_blocking
        board.set_password(setting)
    }).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recovery { project: String, original: Option<String>, replacement: Option<String>, enroll: Option<Vec<String>> }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleChange { project: String, actor: String, grant: bool }

async fn set_role(State(board): State<Board>, request: Request) -> Result<StatusCode> {
    if digest(&bearer(request.headers())?) != board.admin_hash { return Err(unauthorized()); }
    let RoleChange { project, actor, grant } = body(request).await?;
    if !crate::valid_project(&project) { return Err(invalid("invalid project")); }
    blocking(move || {
        let mut db = board.lock()?;
        let tx = db.transaction()?;
        if grant {
            let scope = serde_json::to_string(&[format!("{project}/*")])?;
            let id: u64 = tx.query_row("SELECT id FROM credentials WHERE actor=?1 AND channels=?2 AND revoked=0
                AND (expires IS NULL OR expires>?3) AND hash NOT LIKE 'restricted:%'
                AND id NOT IN (SELECT credential FROM shared_invites)
                AND id NOT IN (SELECT credential FROM credential_grants)", params![actor,scope,now()], |r| r.get(0)).optional()?
                .ok_or_else(|| invalid("expected active personal board member"))?;
            if !project_exists(&tx,&project)? { return Err(invalid("unknown board")); }
            tx.execute("INSERT OR IGNORE INTO recovery_admins VALUES (?1,?2)",params![id,project])?;
        } else {
            tx.execute("DELETE FROM recovery_admins WHERE project=?1 AND credential IN (SELECT id FROM credentials WHERE actor=?2)",params![project,actor])?;
        }
        tx.execute("INSERT INTO recovery_log VALUES (?1,?2,'host',?3,?4)",params![now(),project,if grant {"grant"} else {"revoke"},actor])?;
        tx.commit()?;
        Ok(())
    }).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn delegated(db: &Connection, token: &str) -> Result<(String,String)> {
    let who = Board::identity(db,token,None)?;
    let project: String = db.query_row("SELECT project FROM recovery_admins WHERE credential=?1",[who.id],|r|r.get(0)).optional()?.ok_or_else(forbidden)?;
    if who.channels != [format!("{project}/*")] { return Err(forbidden()); }
    Ok((project,who.actor))
}

async fn my_role(State(board): State<Board>, headers: HeaderMap) -> Result<impl IntoResponse> {
    let token = bearer(&headers)?;
    let project = blocking(move || { let db=board.lock()?; Ok(delegated(&db,&token)?.0) }).await?;
    Ok(([("cache-control", "no-store")], Json(project)))
}

async fn recover(State(board): State<Board>, request: Request) -> Result<impl IntoResponse> {
    let token = bearer(request.headers())?;
    let input: Recovery = body(request).await?;
    let result = blocking(move || board.authorized_recovery(&token,input)).await?;
    Ok(([("cache-control", "no-store")], Json(result)))
}

impl Board {
    #[cfg(test)]
    fn recover_member(&self, input: Recovery) -> Result<serde_json::Value> {
        self.recovery_transaction(None,input)
    }
    fn authorized_recovery(&self, token: &str, input: Recovery) -> Result<serde_json::Value> {
        self.recovery_transaction((digest(token)!=self.admin_hash).then_some(token),input)
    }
    fn recovery_transaction(&self, delegate: Option<&str>, input: Recovery) -> Result<serde_json::Value> {
        let Recovery { project, original, replacement, enroll } = input;
        if !crate::valid_project(&project) { return Err(invalid("invalid project")); }
        let mut db = self.lock()?;
        let tx = db.transaction()?;
        let operator = if let Some(token) = delegate {
            let (scope,actor) = delegated(&tx,token)?;
            if scope != project { return Err(forbidden()); }
            actor
        } else { "host".to_string() };
        if !project_exists(&tx, &project)? { return Err(invalid("unknown board")); }
        let scope = serde_json::to_string(&[format!("{project}/*")])?;
        let at = now();
        // Legacy password joins lack a source marker. Only an admin can confirm individual IDs.
        let members = tx.prepare("SELECT c.id,c.actor,n.name,c.expires,p.credential IS NOT NULL FROM credentials c
            LEFT JOIN actor_display_names n ON n.credential=c.id
            LEFT JOIN password_members p ON p.credential=c.id
            WHERE c.channels=?1 AND c.revoked=0 AND c.expires IS NOT NULL
            AND c.actor GLOB 'guest-*' AND length(c.actor)=22 AND substr(c.actor,7) NOT GLOB '*[^0-9a-f]*'
            AND c.hash NOT LIKE 'restricted:%'
            AND c.id NOT IN (SELECT credential FROM shared_invites)
            AND c.id NOT IN (SELECT credential FROM invite_members)
            AND c.id NOT IN (SELECT credential FROM credential_grants) ORDER BY c.id")?
            .query_map([scope], |r| Ok((r.get::<_,u64>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,u64>(3)?,r.get::<_,bool>(4)?)))?
            .collect::<std::result::Result<Vec<_>,_>>()?;
        if let Some(actors) = enroll {
            if actors.is_empty() || original.is_some() || replacement.is_some() {
                return Err(invalid("supply only verified active members"));
            }
            for actor in &actors {
                let member = members.iter().find(|m| m.1 == *actor && m.3 > at)
                    .ok_or_else(|| invalid("unknown or inactive member; no memberships changed"))?;
                if member.4 { continue; }
                tx.execute("INSERT OR IGNORE INTO password_members(credential) VALUES (?1)", [member.0])?;
                tx.execute("UPDATE credentials SET expires=MAX(expires,?1) WHERE id=?2", params![at+MEMBER_LIFETIME,member.0])?;
            }
            tx.execute("INSERT INTO recovery_log VALUES (?1,?2,?3,'enroll',?4)",params![at,project,operator,serde_json::to_string(&actors)?])?;
            tx.commit()?;
            return Ok(serde_json::json!({"renewable":actors}));
        }
        let Some(actor) = original else {
            if replacement.is_some() { return Err(invalid("missing original actor")); }
            return Ok(serde_json::Value::Array(members.iter().map(|(_,actor,name,expiry,renewable)|
                serde_json::json!({"actor":actor,"name":name,"expired":*expiry<=at,"expires":expiry,"renewable":renewable})).collect()));
        };
        let &(id,_,_,expiry,_) = members.iter().find(|m| m.1==actor).ok_or_else(|| invalid("original member unavailable"))?;
        if expiry>at { return Err(conflict("original membership is still active")); }
        let is_admin = |key:u64| tx.query_row("SELECT EXISTS(SELECT 1 FROM recovery_admins WHERE credential=?1)",[key],|r| r.get::<_,bool>(0));
        if delegate.is_some() && is_admin(id)? { return Err(forbidden()); }
        if let Some(ref new_actor) = replacement {
            let &(new_id,_,_,_,_) = members.iter().find(|m| m.1==*new_actor && m.0>id && m.3>at)
                .ok_or_else(|| invalid("expected newer active password member on the same board"))?;
            // Move only the verified replacement login. Both actor records remain for history.
            if is_admin(new_id)? { return Err(conflict("revoke the replacement recovery role first")); }
            let hash: String = tx.query_row("SELECT hash FROM credentials WHERE id=?1",[new_id],|r| r.get(0))?;
            tx.execute("UPDATE credentials SET revoked=1,hash=?1 WHERE id=?2",params![digest(&random_token()),new_id])?;
            tx.execute("UPDATE credentials SET hash=?1 WHERE id=?2",params![hash,id])?;
        }
        tx.execute("INSERT OR IGNORE INTO password_members(credential) VALUES (?1)",[id])?;
        tx.execute("UPDATE credentials SET expires=?1 WHERE id=?2",params![at+MEMBER_LIFETIME,id])?;
        tx.execute("INSERT INTO recovery_log VALUES (?1,?2,?3,'restore',?4)",params![at,project,operator,serde_json::to_string(&(&actor,&replacement))?])?;
        tx.commit()?;
        Ok(serde_json::json!({"restored":actor,"retired":replacement}))
    }
}

async fn join(State(board): State<Board>, request: Request) -> Result<impl IntoResponse> {
    let slot = board.passwords.joins.clone().try_acquire_owned().map_err(|_| busy())?;
    board.passwords.charge(Instant::now())?;
    let attempt: Attempt = body(request).await.map_err(|_| denied())?;
    if !crate::valid_project(&attempt.project) || !valid_password(&attempt.password) { return Err(denied()); }
    let member = blocking(move || {
        let _slot = slot;
        board.password_join(attempt)
    }).await?;
    Ok(([("cache-control", "no-store")], Json(member)))
}

pub(super) fn project_exists(db: &Connection, project: &str) -> Result<bool> {
    // Match sharing's existing-project check: at least one project/ channel.
    // A binary prefix range uses the primary key without SQL LIKE metacharacters.
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM channels WHERE name>=?1 AND name<?2)",
        params![format!("{project}/"), format!("{project}0")], |r| r.get(0))?)
}

struct Verifier { salt: Vec<u8>, key: Vec<u8> }

impl Verifier {
    fn derive(password: String) -> Self {
        let mut salt = vec![0; 16];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        let mut key = vec![0; 32];
        pbkdf2::derive(PBKDF2_HMAC_SHA256, ROUNDS, &salt, password.as_bytes(), &mut key);
        Self { salt, key }
    }
}

impl Board {
    fn init_board(&self, Attempt { project, password }: Attempt) -> Result<()> {
        let channel = format!("{project}/general");
        validate_channel(&channel)?;
        let verifier = Verifier::derive(password); // outside the writer lock
        let mut db = self.lock()?;
        let tx = db.transaction()?; // BEGIN IMMEDIATE: check and both inserts share the writer
        // project/* grants also expose the bare root and board-wide metadata, even
        // when no nested channel exists. Never adopt such a namespace via init.
        if project_exists(&tx, &project)? || tx.query_row("SELECT EXISTS(SELECT 1 FROM channels WHERE name=?1)
            OR EXISTS(SELECT 1 FROM areas WHERE board=?1) OR EXISTS(SELECT 1 FROM sprints WHERE board=?1)
            OR EXISTS(SELECT 1 FROM messages WHERE channel=?1)", [&project], |r| r.get::<_, bool>(0))? {
            return Err(conflict("board already exists"));
        }
        deletion::reopen(&tx, &project)?;
        insert_channel(&tx, "local", &channel)?;
        if tx.execute("INSERT INTO board_passwords VALUES (?1,?2,?3) ON CONFLICT(project) DO NOTHING",
            params![project, verifier.salt, verifier.key])? == 0 {
            return Err(conflict("board already exists"));
        }
        tx.commit()?;
        Ok(())
    }

    fn set_password(&self, setting: Setting) -> Result<()> {
        let Setting { project, password } = setting;
        let require_project = |db: &Connection| -> Result<()> {
            if project_exists(db, &project)? { Ok(()) } else { Err(BoardError(StatusCode::NOT_FOUND, "unknown project".into())) }
        };
        let observed = { let db = self.lock()?; require_project(&db)?; cursor(&db)? };
        let verifier = password.map(Verifier::derive);
        let mut db = self.lock()?;
        let tx = db.transaction()?;
        deletion::check_view(&tx, &project, observed)?;
        if let Some(v) = verifier {
            tx.execute("INSERT INTO board_passwords VALUES (?1,?2,?3) ON CONFLICT(project) DO UPDATE SET salt=excluded.salt,pbkdf2_sha256_600k=excluded.pbkdf2_sha256_600k",
                params![project, v.salt, v.key])?;
        } else {
            tx.execute("DELETE FROM board_passwords WHERE project=?1", [project])?;
        }
        tx.commit()?;
        Ok(())
    }

    fn verifier(&self, project: &str) -> Result<Option<Verifier>> {
        Ok(self.lock()?.query_row("SELECT salt,pbkdf2_sha256_600k FROM board_passwords WHERE project=?1", [project],
            |r| Ok(Verifier { salt: r.get(0)?, key: r.get(1)? })).optional()?)
    }

    fn password_join(&self, attempt: Attempt) -> Result<Invite> {
        let stored = self.verifier(&attempt.project)?;
        // Same KDF cost and error for unknown, disabled and wrong passwords.
        let (salt, key) = stored.as_ref().map(|v| (v.salt.as_slice(), v.key.as_slice())).unwrap_or((&[0; 16], &[0; 32]));
        pbkdf2::verify(PBKDF2_HMAC_SHA256, ROUNDS, salt, attempt.password.as_bytes(), key).map_err(|_| denied())?;
        self.admit_verified(&attempt.project, stored.as_ref().ok_or_else(denied)?)
    }

    fn admit_verified(&self, project: &str, verified: &Verifier) -> Result<Invite> {
        let mut db = self.lock()?;
        let tx = db.transaction()?;
        // The random salt identifies this setting, even on rotation to the same
        // password. Recheck and mint in one write transaction, never across a KDF.
        let current: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM board_passwords WHERE project=?1 AND salt=?2 AND pbkdf2_sha256_600k=?3)",
            params![project, verified.salt, verified.key], |r| r.get(0))?;
        if !current || !project_exists(&tx, project)? { return Err(denied()); }
        let member = Self::personal_credential(&tx, vec![format!("{project}/*")])?;
        tx.execute("INSERT INTO password_members(credential) VALUES (?1)", [member.id])?;
        tx.commit()?;
        Ok(member)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_legacy_member_and_rebind_only_a_verified_same_board_login() {
        let dir = tempfile::tempdir().unwrap();
        let host = random_token();
        let board = Board::open(dir.path().join("test.db"), &host, &random_token()).unwrap();
        let attempt = |name: &str| Attempt { project:name.into(), password:"test-only-password".into() };
        for name in ["team","outside"] { board.init_board(attempt(name)).unwrap(); }
        let old = board.password_join(attempt("team")).unwrap();
        let new = board.password_join(attempt("team")).unwrap();
        let outside = board.password_join(attempt("outside")).unwrap();
        let id = board.action(&host,None,None,Action::Post { channel:"team/general".into(),text:"original card".into(),labels:Default::default(),task:true,needs:vec![],assignee:Some(old.actor.clone()) }).unwrap().id.unwrap();
        let restore = |replacement| board.recover_member(Recovery {project:"team".into(),original:Some(old.actor.clone()),replacement,enroll:None});
        let expire = || board.lock().unwrap().execute("UPDATE credentials SET expires=?1 WHERE id=?2",params![now()-1,old.id]).unwrap();
        assert!(restore(None).is_err());
        board.lock().unwrap().execute("DELETE FROM password_members",[]).unwrap();
        expire();
        assert!(restore(Some(outside.actor)).is_err());
        assert!(board.snapshot(&old.token).is_err());
        restore(None).unwrap();
        board.snapshot(&old.token).unwrap();
        expire();
        restore(Some(new.actor.clone())).unwrap();
        assert!(board.snapshot(&old.token).is_err());
        board.action(&new.token,None,None,Action::Claim {id,lease_secs:60}).unwrap();
        let db = board.lock().unwrap();
        assert_eq!(Board::identity(&db,&new.token,None).unwrap().actor,old.actor);
        db.execute("UPDATE credentials SET revoked=1 WHERE id=?1",[old.id]).unwrap();
        drop(db);
        expire();
        assert!(restore(None).is_err());
    }

    #[test]
    fn active_legacy_members_keep_their_logins_and_renew_after_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let host = random_token();
        let admin = random_token();
        let board = Board::open(&path, &host, &admin).unwrap();
        let attempt = || Attempt { project:"team".into(), password:"test-only-password".into() };
        board.init_board(attempt()).unwrap();
        let first = board.password_join(attempt()).unwrap();
        let second = board.password_join(attempt()).unwrap();
        let expired = board.password_join(attempt()).unwrap();
        let request = |enroll| Recovery {project:"team".into(),original:None,replacement:None,enroll};
        {
            let db = board.lock().unwrap();
            db.execute("DELETE FROM password_members",[]).unwrap();
            db.execute("UPDATE credentials SET expires=?1 WHERE id=?2",params![now()-1,expired.id]).unwrap();
        }
        assert!(board.recover_member(request(Some(vec![first.actor.clone(), expired.actor]))).is_err());
        assert_eq!(board.recover_member(request(None)).unwrap()[0]["renewable"], false);
        board.recover_member(request(Some(vec![first.actor.clone(),second.actor.clone()]))).unwrap();
        drop(board);
        let board = Board::open(&path,&host,&admin).unwrap();
        for member in [first,second] {
            let db = board.lock().unwrap();
            db.execute("UPDATE credentials SET expires=?1 WHERE id=?2",params![now()+60,member.id]).unwrap();
            let expected = now()+MEMBER_LIFETIME;
            assert_eq!(Board::identity(&db,&member.token,None).unwrap().actor,member.actor);
            let expiry: u64 = db.query_row("SELECT expires FROM credentials WHERE id=?1",[member.id],|r|r.get(0)).unwrap();
            assert!(expiry>=expected);
        }
        assert!(board.snapshot(&expired.token).is_err());
    }

    #[test]
    fn password_members_renew_on_use_but_not_after_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.db");
        let host = random_token();
        let admin = random_token();
        let board = Board::open(&path, &host, &admin).unwrap();
        let attempt = || Attempt { project: "team".into(), password: "test-only-membership".into() };
        board.init_board(attempt()).unwrap();
        let member = board.password_join(attempt()).unwrap();
        drop(board);
        let board = Board::open(&path, &host, &admin).unwrap();
        let set_expiry = |at: u64| board.lock().unwrap().execute("UPDATE credentials SET expires=?1 WHERE id=?2", params![at, member.id]).unwrap();
        set_expiry(now() + 60);
        let expected = now() + MEMBER_LIFETIME;
        board.snapshot(&member.token).unwrap();
        let expires: u64 = board.lock().unwrap().query_row("SELECT expires FROM credentials WHERE id=?1", [member.id], |r| r.get(0)).unwrap();
        assert!(expires >= expected);
        set_expiry(now() - 1);
        assert!(board.snapshot(&member.token).is_err());
    }

    #[test]
    fn init_verifier_conflict_rolls_back_channel_and_event() {
        let dir = tempfile::tempdir().unwrap();
        let host = random_token();
        let board = Board::open(dir.path().join("test.db"), &host, &random_token()).unwrap();
        // Force a conflict on the final write, after the channel and event inserts.
        let old = Verifier::derive("previous-secret".into());
        board.lock().unwrap().execute("INSERT INTO board_passwords VALUES ('pending',?1,?2)",
            params![old.salt.clone(), old.key.clone()]).unwrap();
        let error = board.init_board(Attempt { project: "pending".into(), password: "different".into() }).unwrap_err();
        assert_eq!(error.0, StatusCode::CONFLICT);
        assert_eq!(board.snapshot(&host).unwrap().channels, ["general"]);
        assert!(board.events(&host, 0).unwrap().is_empty());
        let unchanged = board.verifier("pending").unwrap().unwrap();
        assert_eq!((unchanged.salt, unchanged.key), (old.salt, old.key));
    }

    #[test]
    fn sliding_window_expires_without_extending_lockout_on_rejection() {
        let admission = Admission::default();
        let start = Instant::now();
        for _ in 0..JOIN_BURST { admission.charge(start).unwrap(); }
        assert_eq!(admission.charge(start + JOIN_WINDOW / 2).unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
        admission.charge(start + JOIN_WINDOW).unwrap();
    }

    #[test]
    fn canceled_join_requests_still_bound_the_blocking_workers() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::open(dir.path().join("test.db"), &random_token(), &random_token()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let request = || Request::builder().header("content-type", "application/json")
            .body(axum::body::Body::from(r#"{"project":"missing","password":"attempt"}"#)).unwrap();

        // Block both workers at their first DB read, not on KDF timing. Dropping
        // each pending request models a client disconnect after the worker starts.
        let guard = board.lock().unwrap();
        rt.block_on(async {
            for _ in 0..2 {
                tokio::select! { biased;
                    _ = join(State(board.clone()), request()) => panic!("worker should be blocked"),
                    _ = std::future::ready(()) => ()
                }
            }
            let result = join(State(board.clone()), request()).await;
            assert!(matches!(result, Err(BoardError(StatusCode::TOO_MANY_REQUESTS, _))));
            assert_eq!(board.passwords.admin.available_permits(), 1);
        });
        drop(guard);
        drop(rt); // waits for detached blocking workers
        assert_eq!(board.passwords.joins.available_permits(), 2);
    }

    #[test]
    fn stale_verification_cannot_mint_after_rotation_disable_or_project_recreation() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let (host, admin) = (random_token(), random_token());
        let board = Board::open(&db_path, &host, &admin).unwrap();
        let channel = || Action::CreateChannel { channel: "team/chat".into() };
        board.action(&host, None, None, channel()).unwrap();
        let secret = "fixture-password-not-for-persistence";
        let setting = |enabled| Setting { project: "team".into(), password: if enabled { Some(secret.into()) } else { None } };
        board.set_password(setting(true)).unwrap();
        drop(board);
        let board = Board::open(&db_path, &host, &admin).unwrap();
        let first = board.verifier("team").unwrap().unwrap();
        pbkdf2::verify(PBKDF2_HMAC_SHA256, ROUNDS, &first.salt, secret.as_bytes(), &first.key).unwrap();
        board.set_password(setting(true)).unwrap(); // even the same password has a new salt
        let second = board.verifier("team").unwrap().unwrap();
        assert_ne!(first.salt, second.salt);
        assert_ne!(first.key, second.key);
        assert_eq!(board.admit_verified("team", &first).unwrap_err().0, StatusCode::UNAUTHORIZED);
        board.set_password(setting(false)).unwrap();
        assert_eq!(board.admit_verified("team", &second).unwrap_err().0, StatusCode::UNAUTHORIZED);
        board.set_password(setting(true)).unwrap();
        let third = board.verifier("team").unwrap().unwrap();
        board.action(&host, None, None, Action::DeleteChannel { channel: "team/chat".into() }).unwrap();
        board.action(&host, None, None, channel()).unwrap();
        assert!(board.verifier("team").unwrap().is_none());
        assert_eq!(board.admit_verified("team", &third).unwrap_err().0, StatusCode::UNAUTHORIZED);
        let n: u64 = board.lock().unwrap().query_row("SELECT count(*) FROM credentials", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1); // only bootstrap; stale attempts didn't create identities
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                assert!(!std::fs::read(path).unwrap().windows(secret.len()).any(|w| w == secret.as_bytes()));
            }
        }
    }
}