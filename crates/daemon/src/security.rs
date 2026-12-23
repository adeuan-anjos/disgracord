//! Identidade do usuário atual e controle de acesso ao Named Pipe.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PWSTR, Result};

/// SID do usuário do processo, no formato `S-1-5-...`.
pub fn current_user_sid() -> Result<String> {
    let mut raw = HANDLE::default();
    // SAFETY: `raw` é válido para escrita; a posse do handle passa a `token`.
    let token = unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw)?;
        OwnedHandle::from_raw_handle(raw.0)
    };
    let mut len = 0;
    // `u64` garante o alinhamento de `TOKEN_USER`; SID + struct têm < 100 bytes.
    let mut buffer = [0u64; 32];
    // SAFETY: o buffer tem o tamanho informado e o alinhamento exigido, e o
    // SID apontado por `TOKEN_USER` fica dentro dele.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut len,
        )?;
        sid_to_string((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

/// # Safety
/// `sid` deve apontar para um SID válido.
unsafe fn sid_to_string(sid: PSID) -> Result<String> {
    let mut text = PWSTR::null();
    // SAFETY: garantido por quem chama; o texto é liberado com `LocalFree`.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text)?;
        let owned = String::from_utf16_lossy(text.as_wide());
        LocalFree(Some(HLOCAL(text.as_ptr().cast())));
        Ok(owned)
    }
}

/// Descritor que pertence ao usuário e só dá acesso a ele.
#[derive(Debug)]
pub struct UserOnlyDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: memória própria, imutável depois de criada.
unsafe impl Send for UserOnlyDescriptor {}
// SAFETY: idem.
unsafe impl Sync for UserOnlyDescriptor {}

impl UserOnlyDescriptor {
    pub fn new(sid: &str) -> Result<Self> {
        // `P` impede herança. O dono explícito permite ao cliente conferir quem
        // criou o pipe, mesmo se o daemon rodar elevado.
        let sddl = HSTRING::from(format!("O:{sid}D:P(A;;GA;;;{sid})"));
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a string vive durante a chamada; a memória é liberada no `Drop`.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &sddl,
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
        }
        Ok(Self(descriptor))
    }

    /// Válido enquanto `self` existir.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for UserOnlyDescriptor {
    fn drop(&mut self) {
        // SAFETY: alocado pelo Windows com `LocalAlloc`, liberado uma vez.
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// SID do dono de um objeto do kernel (ex.: a outra ponta de um pipe).
pub fn owner_sid(object: &impl AsRawHandle) -> Result<String> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: handle válido durante a chamada; `owner` aponta para dentro de
    // `descriptor`, liberado só depois da conversão.
    unsafe {
        GetSecurityInfo(
            HANDLE(object.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let sid = sid_to_string(owner);
        LocalFree(Some(HLOCAL(descriptor.0)));
        sid
    }
}
