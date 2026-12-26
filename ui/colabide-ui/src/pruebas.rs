//! Ganchos de pruebas y depuración (variables COLABIDE_* de captura, órdenes, estado, motores
//! falsos…). Sólo existen compilando con `--features pruebas` (scripts/dev.sh y las pruebas);
//! en la versión final (scripts/package.sh) `var` no lee el entorno: nadie puede activarlos.

#[cfg(feature = "pruebas")]
pub fn var(k: &str) -> Result<String, std::env::VarError> {
    std::env::var(k)
}

#[cfg(not(feature = "pruebas"))]
pub fn var(_: &str) -> Result<String, std::env::VarError> {
    Err(std::env::VarError::NotPresent)
}

pub fn var_os(k: &str) -> Option<std::ffi::OsString> {
    var(k).ok().map(Into::into)
}

#[cfg(test)]
mod tests {
    /// Sin la feature pruebas (versión final) ninguna variable de pruebas tiene efecto.
    #[test]
    fn ganchos_solo_con_la_feature_pruebas() {
        // SAFETY: variable propia de esta prueba; ninguna otra la lee.
        unsafe { std::env::set_var("COLABIDE_PRUEBA_GANCHO", "1") };
        let leida = super::var("COLABIDE_PRUEBA_GANCHO").is_ok();
        assert_eq!(leida, cfg!(feature = "pruebas"));
        assert_eq!(super::var_os("COLABIDE_PRUEBA_GANCHO").is_some(), cfg!(feature = "pruebas"));
    }
}
