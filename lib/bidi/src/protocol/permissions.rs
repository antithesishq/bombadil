use serde::Serialize;

use crate::Empty;

#[derive(Debug, Serialize)]
pub struct PermissionDescriptor {
    pub name: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionState {
    Granted,
}

#[derive(Debug, Serialize)]
pub struct SetPermission {
    pub descriptor: PermissionDescriptor,
    pub state: PermissionState,
    pub origin: String,
}
command!(SetPermission, "permissions.setPermission", Empty);
