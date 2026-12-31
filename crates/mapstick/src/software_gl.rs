// SPDX-FileCopyrightText: 2026 Mikołaj
// SPDX-License-Identifier: GPL-3.0-only

//! OpenGL liczone procesorem zamiast kartą graficzną.
//!
//! Bez sterownika grafiki (Linux na Chromebooku, część maszyn wirtualnych)
//! Mesa podstawia llvmpipe: OpenGL działa bez żadnego błędu, tylko tak wolno,
//! że listy się nie rozwijają, a pole szukania nie nadąża za klawiaturą.
//! Renderer programowy Slinta przerysowuje tylko to, co się zmieniło, więc na
//! tym samym procesorze okno działa normalnie.

use std::{
    ffi::{CStr, c_char, c_uint, c_void},
    os::unix::process::CommandExt,
};

use slint::{ComponentHandle, GraphicsAPI, RenderingState};

const GL_RENDERER: c_uint = 0x1F01;

/// Czy nazwa z `GL_RENDERER` oznacza OpenGL liczone procesorem.
fn is_software(renderer: &str) -> bool {
    let name = renderer.to_ascii_lowercase();

    ["llvmpipe", "softpipe", "swrast", "swiftshader"]
        .iter()
        .any(|known| name.contains(known))
}

/// Pyta OpenGL okna, kto naprawdę rysuje. Osobne sprawdzenie przed startem
/// mogłoby trafić na inną kartę niż ta, której użyje okno.
fn renderer_name(api: &GraphicsAPI) -> Option<String> {
    let GraphicsAPI::NativeOpenGL { get_proc_address } = api else {
        return None;
    };

    let address: *const c_void = get_proc_address(c"glGetString");
    if address.is_null() {
        return None;
    }

    // SAFETY: niepusty adres `glGetString` ma dokładnie tę sygnaturę,
    // a w RenderingSetup kontekst OpenGL okna jest bieżący w tym wątku.
    let name = unsafe {
        let get_string: extern "system" fn(c_uint) -> *const c_char = std::mem::transmute(address);
        get_string(GL_RENDERER)
    };
    if name.is_null() {
        return None;
    }

    // SAFETY: OpenGL oddaje statyczny napis zakończony zerem.
    Some(
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned(),
    )
}

/// Przed pierwszą klatką sprawdza OpenGL okna i jeśli liczy je procesor,
/// uruchamia MapSticka od nowa z rendererem programowym Slinta.
///
/// `SLINT_BACKEND` ustawione ręcznie znaczy, że ktoś wybrał renderer
/// świadomie — wtedy nie zgadujemy. Ta sama zmienna pilnuje, żeby nowe
/// uruchomienie nie zaczęło się od początku.
pub fn avoid(ui: &impl ComponentHandle) {
    if std::env::var_os("SLINT_BACKEND").is_some() {
        return;
    }

    let result = ui.window().set_rendering_notifier(|state, api| {
        if !matches!(state, RenderingState::RenderingSetup) {
            return;
        }

        let Some(name) = renderer_name(api) else {
            return;
        };
        tracing::debug!("OpenGL renderer: {name}");

        if is_software(&name) {
            tracing::info!("OpenGL runs on the CPU ({name}), starting with the software renderer");
            restart();
        }
    });

    // Slint mógł sam wybrać renderer bez OpenGL — wtedy nie ma czego sprawdzać.
    if let Err(e) = result {
        tracing::debug!("OpenGL not checked: {e}");
    }
}

/// `exec`, a nie nowy proces: numer procesu się nie zmienia, więc AppImage
/// nie odmontuje się pod nogami, a wątki, które już ruszyły, nie zapisują
/// tych samych plików co następca. Wraca tylko wtedy, gdy się nie udało —
/// wtedy zostaje powolne okno, co jest lepsze niż żadne.
fn restart() {
    let error = match std::env::current_exe() {
        Ok(program) => std::process::Command::new(program)
            .args(std::env::args_os().skip(1))
            .env("SLINT_BACKEND", "winit-software")
            .exec(),
        Err(e) => e,
    };

    tracing::warn!("Could not start MapStick again: {error}");
}

#[cfg(test)]
mod tests {
    use super::is_software;

    #[test]
    fn recognises_cpu_renderers() {
        assert!(is_software("llvmpipe (LLVM 19.1.7, 256 bits)"));
        assert!(is_software("softpipe"));
        assert!(is_software("Software Rasterizer (swrast)"));
        assert!(is_software(
            "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero)), SwiftShader driver)"
        ));
    }

    #[test]
    fn leaves_real_gpus_alone() {
        assert!(!is_software("Mesa Intel(R) UHD Graphics 770 (ADL-S GT1)"));
        assert!(!is_software(
            "AMD Radeon Graphics (radeonsi, renoir, ACO, DRM 3.64)"
        ));
        assert!(!is_software("NVIDIA GeForce RTX 3060/PCIe/SSE2"));
        assert!(!is_software("virgl (Mesa Intel(R) UHD Graphics)"));
    }
}
