; SPDX-License-Identifier: AGPL-3.0-or-later
; Project-owned flat protected-mode ATA PIO probe.
; Intel 80386 Programmer's Reference Manual §10.3, REP INS/OUTS;
; ATA-2 §§6.2 and 8.3–8.4. See scheduler.md §Bulk string port transfers.
; Reproduce: nasm -f bin tools/ide-string/rep-insw.asm -o tools/ide-string/rep-insw.bin
bits 16
org 0xf8000
start:
    cli
    cld
    lgdt [cs:gdt_pointer - $$]
    smsw ax
    or ax, 1
    lmsw ax
    jmp dword 8:protected
align 8
gdt:
    dq 0
    dq 0x00cf9a000000ffff
    dq 0x00cf92000000ffff
gdt_pointer:
    dw 23
    dd gdt
bits 32
protected:
    mov ax, 16
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov esp, 0x90000
    mov edi, 0x100000
    xor ebx, ebx
read_sector:
    call address
    mov al, 0x20
    out dx, al
    mov dx, 0x1f0
    mov ecx, 256
    rep insw
    inc ebx
    cmp ebx, 8192
    jne read_sector
    ; A different payload makes dropped OUTS data visible on the overlay.
    mov edi, 0x80000
    mov eax, 0xa500
    mov ecx, 1024
fill_write_buffer:
    stosw
    inc ax
    loop fill_write_buffer
    mov esi, 0x80000
    xor ebx, ebx
write_sector:
    call address
    mov al, 0x30
    out dx, al
    mov dx, 0x1f0
    mov ecx, 256
    rep outsw
    inc ebx
    cmp ebx, 4
    jne write_sector
    hlt
address:
    mov dx, 0x1f6
    mov al, 0xe0
    out dx, al
    mov dx, 0x1f2
    mov al, 1
    out dx, al
    inc dx
    mov eax, ebx
    out dx, al
    inc dx
    shr eax, 8
    out dx, al
    inc dx
    shr eax, 8
    out dx, al
    mov dx, 0x1f7
    ret
bits 16
times 0x7ff0 - ($ - $$) db 0
    jmp 0xf800:0
    times 0x8000 - ($ - $$) db 0
