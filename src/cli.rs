use rand::Rng;
use rand::distr::Alphanumeric;
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait,
    QueryFilter,
};

use crate::db::tokens;

const TOKEN_LEN: usize = 40;

pub fn generate_token() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(TOKEN_LEN)
        .map(char::from)
        .collect()
}

pub async fn token_command(args: &[String], db: &DatabaseConnection) -> Result<(), String> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(usage());
    };

    match sub {
        "add" => {
            let Some(token) = args.get(1) else {
                return Err(usage());
            };
            insert_token(db, token).await?;
            println!("Added token {token}");
            Ok(())
        }
        "gen" => {
            let token = generate_token();
            insert_token(db, &token).await?;
            println!("{token}");
            Ok(())
        }
        "rm" => {
            let Some(token) = args.get(1) else {
                return Err(usage());
            };
            let res = tokens::Entity::delete_many()
                .filter(tokens::Column::Token.eq(token))
                .exec(db)
                .await
                .map_err(|e| format!("database error: {e}"))?;
            if res.rows_affected == 0 {
                return Err(format!("token not found: {token}"));
            }
            println!("Removed token {token}");
            Ok(())
        }
        "list" => {
            let rows = tokens::Entity::find()
                .all(db)
                .await
                .map_err(|e| format!("database error: {e}"))?;
            for row in rows {
                println!("{}", row.token);
            }
            Ok(())
        }
        _ => Err(usage()),
    }
}

async fn insert_token(db: &DatabaseConnection, token: &str) -> Result<(), String> {
    let exists = tokens::Entity::find()
        .filter(tokens::Column::Token.eq(token))
        .count(db)
        .await
        .map_err(|e| format!("database error: {e}"))?;
    if exists > 0 {
        return Err(format!("token already exists: {token}"));
    }
    let model = tokens::ActiveModel {
        token: ActiveValue::Set(token.to_string()),
        ..Default::default()
    };
    model
        .insert(db)
        .await
        .map_err(|e| format!("database error: {e}"))?;
    Ok(())
}

fn usage() -> String {
    "usage: ollama-token-api token <add|gen|rm|list> [token]".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_token_has_expected_shape() {
        let token = generate_token();
        assert_eq!(token.len(), TOKEN_LEN);
        assert!(token.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(token, generate_token());
    }
}
