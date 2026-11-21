#[allow(unused_imports)]
use super::*;
use dinoco::Entity;

#[derive(Debug, Clone, Entity, ::dinoco::serde::Serialize, ::dinoco::serde::Deserialize)]
#[serde(crate = "::dinoco::serde")]
#[dinoco(table_name = "pix")]
#[dinoco(watch_changes)]
pub struct Pix {
    #[dinoco(primary_key, auto_generate = uuid)]
    pub id: ::dinoco::Uuid,

    pub business_id: ::dinoco::Uuid,

    pub profit_id: Option<::dinoco::Uuid>,

    pub background_job_id: Option<::dinoco::Uuid>,

    pub amount_cents: i64,

    #[dinoco(enum, default = ChargeStatus::PENDING)]
    pub status: ChargeStatus,

    pub txid: String,

    pub qr_code: String,

    pub payer_name: Option<String>,

    pub payer_document: Option<String>,

    pub expires_at: ::dinoco::chrono::DateTime<::dinoco::chrono::Utc>,

    pub paid_at: Option<::dinoco::chrono::DateTime<::dinoco::chrono::Utc>>,

    #[dinoco(default = ::dinoco::chrono::Utc::now())]
    pub created_at: ::dinoco::chrono::DateTime<::dinoco::chrono::Utc>,

    #[dinoco(many_to_one, foreign_key = "business_id", references = "id")]
    pub business: Option<Box<Business>>,

    #[dinoco(many_to_one, foreign_key = "profit_id", references = "id")]
    pub profit: Option<Box<Profit>>,

    #[dinoco(many_to_one, foreign_key = "background_job_id", references = "id")]
    pub background_job: Option<Box<BackgroundJob>>,

    #[dinoco(one_to_many, foreign_key = "pix_id", references = "id")]
    pub supports: Vec<Support>,

}
