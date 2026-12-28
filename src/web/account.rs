use super::*;

async fn cuenta(w: &Web, user: auth::User, message: &str) -> Result<Response> {
    dashboard_section(w, user, message, "cuenta").await
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub(super) enum Change {
    Email {
        current: String,
        email: String,
    },
    Confirm {
        code: String,
    },
    Password {
        current: String,
        password: String,
        confirm: String,
    },
    Delete {
        current: String,
    },
}

// Recheck after password hashing or mail I/O: logout/reset can race the form.
pub(super) fn check_session(db: &Connection, user: &auth::User) -> Result<()> {
    db.query_row(
        "SELECT 1 FROM sessions JOIN logins USING(access)
         WHERE access=? AND id=? AND expires>unixepoch() AND email=?",
        params![user.access, user.session, user.email],
        |_| Ok(()),
    )
    .optional()
    .map_err(|_| INTERNAL)?
    .ok_or(StatusCode::UNAUTHORIZED)
}

pub(super) async fn change(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(form): Form<Change>,
) -> Result<Response> {
    let user = w.user(&h).await?;
    if user.email == w.admin && !matches!(&form, Change::Password { .. }) {
        return cuenta(
            &w,
            user,
            "El correo y la baja del administrador se gestionan en el servidor.",
        )
        .await;
    }
    if let Change::Confirm { code } = form {
        w.limit(&format!("confirm:{}", user.access), 8, 600).await?;
        let email = update_email(&w, &user, None, Some(&code)).await?;
        return email_result(&w, user, email, true).await;
    }
    let current = match &form {
        Change::Email { current, .. }
        | Change::Delete { current }
        | Change::Password { current, .. } => current.clone(),
        Change::Confirm { .. } => unreachable!(),
    };
    w.limit(&format!("account:{}", user.access), 10, 600)
        .await?;
    let hash: String = w
        .app
        .db
        .lock()
        .await
        .query_row(
            "SELECT password FROM logins WHERE access=?",
            [&user.access],
            |r| r.get(0),
        )
        .map_err(|_| INTERNAL)?;
    match auth::password(current, Some(hash)).await {
        Err(StatusCode::UNAUTHORIZED) => {
            return cuenta(&w, user, "La contraseña actual no es correcta.").await;
        }
        result => {
            result?;
        }
    }
    match form {
        Change::Password {
            password, confirm, ..
        } => {
            if password != confirm || !auth::valid_password(&password) {
                return cuenta(&w, user, auth::policy()).await;
            }
            let hash = auth::password(password, None).await?;
            let mut db = w.app.db.lock().await;
            let tx = db.transaction().map_err(|_| INTERNAL)?;
            check_session(&tx, &user)?;
            tx.execute(
                "UPDATE logins SET password=? WHERE access=?",
                params![hash, user.access],
            )
            .map_err(|_| INTERNAL)?;
            tx.execute("DELETE FROM totp_challenges WHERE access=?", [&user.access])
                .map_err(|_| INTERNAL)?;
            tx.execute("DELETE FROM links WHERE email=?", [&user.email])
                .map_err(|_| INTERNAL)?;
            tx.execute(
                "DELETE FROM session_meta WHERE id IN (SELECT id FROM sessions WHERE access=?)",
                [&user.access],
            )
            .map_err(|_| INTERNAL)?;
            tx.execute("DELETE FROM sessions WHERE access=?", [&user.access])
                .map_err(|_| INTERNAL)?;
            tx.commit().map_err(|_| INTERNAL)?;
        }
        Change::Email { email, .. } => {
            let Ok(email) = auth::normalize(&email) else {
                return cuenta(&w, user, "Introduce un correo válido.").await;
            };
            if email == user.email {
                return cuenta(&w, user, "Ya usas ese correo.").await;
            }
            if let Some(mail) = &w.mail {
                w.limit("mail-global", 60, 600).await?;
                w.limit(&format!("mail:{email}"), 1, 60).await?;
                let code: String = random()?.chars().take(12).collect();
                {
                    let db = w.app.db.lock().await;
                    check_session(&db, &user)?;
                    if !available(&db, &email)? {
                        drop(db);
                        return cuenta(&w, user, "Ese correo no está disponible.").await;
                    }
                    db.execute("INSERT OR REPLACE INTO email_changes(session,email,code,expires) VALUES(?,?,?,unixepoch()+1200)", params![user.session,email,digest(&code)]).map_err(|_| INTERNAL)?;
                }
                let body = format!(
                    "Código para cambiar el correo de AIOTracker: {code}\n\nCaduca en 20 minutos. No lo compartas. Si no has solicitado este cambio, ignora el mensaje."
                );
                let message = if mail
                    .send_alert(&email, "AIOTracker: confirma tu nuevo correo", &body)
                    .await
                    .is_ok()
                {
                    "Introduce el código enviado a tu nuevo correo. Tu dirección actual sigue activa."
                } else {
                    "No se pudo enviar el código. Tu correo no ha cambiado."
                };
                return cuenta(&w, user, message).await;
            }
            {
                let db = w.app.db.lock().await;
                check_session(&db, &user)?;
                let free = available(&db, &email)?;
                drop(db);
                if !free {
                    return cuenta(&w, user, "Ese correo no está disponible.").await;
                }
            }
            let changed = update_email(&w, &user, Some(email), None).await?;
            return email_result(&w, user, changed, false).await;
        }
        Change::Delete { .. } => remove(&w, &user, &user.email).await?,
        Change::Confirm { .. } => unreachable!(),
    }
    auth::logout(State(w), h).await
}

fn available(db: &Connection, email: &str) -> Result<bool> {
    db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM logins WHERE email=?1 UNION ALL SELECT 1 FROM users WHERE name=?1)",
        [email], |r| r.get(0),
    ).map_err(|_| INTERNAL)
}

async fn update_email(
    w: &Web,
    user: &auth::User,
    email: Option<String>,
    code: Option<&str>,
) -> Result<Option<String>> {
    let mut db = w.app.db.lock().await;
    let tx = db.transaction().map_err(|_| INTERNAL)?;
    check_session(&tx, user)?;
    let email = match code {
        Some(value) => tx.query_row(
            "SELECT email FROM email_changes WHERE session=? AND code=? AND expires>unixepoch()",
            params![user.session,digest(value.trim())], |r| r.get(0),
        ).optional().map_err(|_| INTERNAL)?,
        None => email,
    };
    let Some(email) = email else { return Ok(None) };
    if !available(&tx, &email)? {
        return Ok(None);
    }
    tx.execute(
        "UPDATE users SET name=? WHERE access=? AND name=?",
        params![email, user.access, user.email],
    )
    .map_err(|_| INTERNAL)?;
    tx.execute(
        "UPDATE logins SET email=?,verified=? WHERE access=? AND admin=0",
        params![email, code.is_some(), user.access],
    )
    .map_err(|_| INTERNAL)?;
    tx.execute(
        "DELETE FROM links WHERE email IN (?,?)",
        params![user.email, email],
    )
    .map_err(|_| INTERNAL)?;
    tx.execute(
        "DELETE FROM session_meta WHERE id IN (SELECT id FROM sessions WHERE access=? AND id<>?)",
        params![user.access, user.session],
    )
    .map_err(|_| INTERNAL)?;
    tx.execute(
        "DELETE FROM sessions WHERE access=? AND id<>?",
        params![user.access, user.session],
    )
    .map_err(|_| INTERNAL)?;
    tx.execute("DELETE FROM email_changes WHERE session=?", [&user.session])
        .map_err(|_| INTERNAL)?;
    tx.commit().map_err(|_| INTERNAL)?;
    Ok(Some(email))
}

async fn email_result(
    w: &Web,
    mut user: auth::User,
    email: Option<String>,
    verified: bool,
) -> Result<Response> {
    let Some(email) = email else {
        return cuenta(
            w,
            user,
            "Código incorrecto o caducado, o correo no disponible.",
        )
        .await;
    };
    user.email = email;
    user.verified = verified;
    cuenta(
        w,
        user,
        "Correo actualizado. Se han cerrado las demás sesiones.",
    )
    .await
}

pub(super) async fn remove(w: &Web, actor: &auth::User, email: &str) -> Result<()> {
    if actor.email != w.admin && actor.email != email {
        return Err(StatusCode::FORBIDDEN);
    }
    let access = {
        let mut accounts = w.app.accounts.write().await;
        let (access, manifest): (String, String) = {
            let db = w.app.db.lock().await;
            db.query_row(
                "SELECT u.access,u.manifest FROM logins JOIN users u USING(access) WHERE email=? AND admin=0",
                [email], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional().map_err(|_| INTERNAL)?.ok_or(StatusCode::NOT_FOUND)?
        };
        let key = digest(&manifest);
        // Wait for an already-dispatched write before removing its route.
        let active = accounts.get(&key).cloned();
        let _write = match active {
            Some(account) => Some(
                tokio::time::timeout(
                    Duration::from_secs(13),
                    account.write_lock.clone().lock_owned(),
                )
                .await
                .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?,
            ),
            None => None,
        };
        let mut db = w.app.db.lock().await;
        let tx = db.transaction().map_err(|_| INTERNAL)?;
        check_session(&tx, actor)?;
        tx.execute(
            "DELETE FROM session_meta WHERE id IN (SELECT id FROM sessions WHERE access=?)",
            [&access],
        )
        .map_err(|_| INTERNAL)?;
        tx.execute(
            "DELETE FROM email_changes WHERE session IN (SELECT id FROM sessions WHERE access=?)",
            [&access],
        )
        .map_err(|_| INTERNAL)?;
        tx.execute(
            "DELETE FROM users WHERE access=? AND (SELECT admin FROM logins WHERE access=?)=0",
            params![access, access],
        )
        .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM alerts WHERE account=?", [&key])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM delivered WHERE account=?", [&key])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM event_clock WHERE account=?", [&key])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM sync_status WHERE account=?", [&key])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM activity WHERE account=?", [&key])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM connection_health WHERE access=?", [&access])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM totp WHERE access=?", [&access])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM totp_challenges WHERE access=?", [&access])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM passkeys WHERE access=?", [&access])
            .map_err(|_| INTERNAL)?;
        tx.execute("DELETE FROM passkey_challenges WHERE access=?", [&access])
            .map_err(|_| INTERNAL)?;
        for id in [
            format!("login:{email}"),
            format!("mail:{email}"),
            format!("account:{access}"),
            format!("confirm:{access}"),
        ] {
            tx.execute("DELETE FROM attempts WHERE id=?", [digest(&id)])
                .map_err(|_| INTERNAL)?;
        }
        tx.commit().map_err(|_| INTERNAL)?;
        accounts.remove(&key);
        access
    };
    clear_pending(w, &access).await;
    Ok(())
}

async fn clear_pending(w: &Web, access: &str) {
    w.pending.lock().await.retain(|_, p| p.access != access);
}

#[derive(Deserialize)]
pub(super) struct SessionRevoke {
    target: String,
}

pub(super) async fn revoke_sessions(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(f): Form<SessionRevoke>,
) -> Result<Response> {
    let user = w.user(&h).await?;
    let closed = {
        let db = w.app.db.lock().await;
        if f.target == "others" {
            db.execute(
                "DELETE FROM session_meta WHERE id IN (SELECT id FROM sessions WHERE access=? AND id<>?)",
                params![user.access, user.session],
            )
            .map_err(|_| INTERNAL)?;
            db.execute(
                "DELETE FROM sessions WHERE access=? AND id<>?",
                params![user.access, user.session],
            )
            .map_err(|_| INTERNAL)?
        } else {
            db.execute(
                "DELETE FROM session_meta WHERE id IN (SELECT id FROM sessions WHERE access=? AND id=? AND id<>?)",
                params![user.access, f.target, user.session],
            )
            .map_err(|_| INTERNAL)?;
            db.execute(
                "DELETE FROM sessions WHERE access=? AND id=? AND id<>?",
                params![user.access, f.target, user.session],
            )
            .map_err(|_| INTERNAL)?
        }
    };
    let message = if f.target == "others" {
        if closed > 0 {
            "Se han cerrado las demás sesiones."
        } else {
            "No había otras sesiones activas."
        }
    } else if closed > 0 {
        "Sesión cerrada."
    } else {
        "No se puede cerrar esa sesión. Usa Cerrar sesión para la sesión actual."
    };
    cuenta(&w, user, message).await
}

#[derive(Deserialize)]
pub(super) struct Unlink {
    service: String,
    confirm: String,
}

pub(super) async fn unlink(
    State(w): State<Arc<Web>>,
    h: HeaderMap,
    Form(f): Form<Unlink>,
) -> Result<Response> {
    let user = w.user(&h).await?;
    let service: provider::Service = f.service.parse().map_err(|_| BAD)?;
    let message = {
        let mut accounts = w.app.accounts.write().await;
        let mut db = w.app.db.lock().await;
        let tx = db.transaction().map_err(|_| INTERNAL)?;
        check_session(&tx, &user)?;
        let (binding, manifest, active, others): (String, String, bool, bool) = tx.query_row(
            "SELECT c.binding,u.manifest,EXISTS(SELECT 1 FROM active_trackers WHERE access=?1 AND service=?2),
            EXISTS(SELECT 1 FROM connections WHERE access=?1 AND service<>?2)
            FROM connections c JOIN users u USING(access) WHERE access=?1 AND service=?2",
            params![user.access, f.service], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).optional().map_err(|_| INTERNAL)?.ok_or(StatusCode::NOT_FOUND)?;
        if active && others {
            "Antes de desvincular el tracker activo, pulsa Usar en otro tracker."
        } else {
            if f.confirm != if active { "last" } else { "inactive" } {
                return Err(StatusCode::CONFLICT);
            }
            tx.execute(
                "DELETE FROM connections WHERE access=? AND service=?",
                params![user.access, f.service],
            )
            .map_err(|_| INTERNAL)?;
            tx.execute(
                "DELETE FROM oauth WHERE owner=? AND binding=?",
                params![user.access, binding],
            )
            .map_err(|_| INTERNAL)?;
            if active {
                tx.execute("DELETE FROM active_trackers WHERE access=?", [&user.access])
                    .map_err(|_| INTERNAL)?;
            }
            tx.commit().map_err(|_| INTERNAL)?;
            if active {
                accounts.remove(&digest(&manifest));
            }
            "Tracker desvinculado. El historial del proveedor no ha cambiado."
        }
    };
    w.pending
        .lock()
        .await
        .retain(|_, p| p.access != user.access || p.info.service != service);
    dashboard(&w, user, message).await
}
