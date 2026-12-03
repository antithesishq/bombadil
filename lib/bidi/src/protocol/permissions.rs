use serde::Serialize;

use crate::Empty;

#[derive(Debug, Clone, Serialize)]
pub struct PermissionDescriptor {
    pub name: String,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionState {
    Granted,
    Denied,
    Prompt,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetPermission {
    pub descriptor: PermissionDescriptor,
    pub state: PermissionState,
    pub origin: String,
}
command!(SetPermission, "permissions.setPermission", Empty);
