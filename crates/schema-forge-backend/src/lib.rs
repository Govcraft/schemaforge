pub mod account_erasure;
pub use account_erasure::AccountErasureCounts;
pub mod auth;
pub mod entity;
pub mod entity_auth_store;
pub mod error;
pub mod invite_store;
pub mod oauth_identity;
pub mod tenant;
pub mod traits;
pub mod user_store;

pub use auth::{RecordAccessPolicy, PLATFORM_ADMIN_ROLE};
pub use entity::{Entity, QueryResult};
pub use entity_auth_store::{compute_role_rank, DynEntityStore, EntityAuthStore};
pub use error::BackendError;
pub use invite_store::{
    EntityInviteStore, ForgeInvitation, InvitationListQuery, InvitationPage, InvitationTransition,
    InviteStatus, InviteStore, NewInvitation, FORGE_INVITATION_SCHEMA,
};
pub use tenant::TenantRef;
pub use tenant::{TenantConfig, TenantConfigError, TenantLevel};
pub use traits::{EntityStore, SchemaBackend, SchemaChange};
pub use user_store::{AuthStore, ForgeUser};

/// Optional atomic record mutation types.
pub mod conditional;

/// Optional durable create reconciliation types.
pub mod create_intent;

/// Validation for atomic tenant creator membership.
pub mod onboarding;
