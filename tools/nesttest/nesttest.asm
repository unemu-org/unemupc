; SPDX-License-Identifier: AGPL-3.0-or-later
; Reenter a suspended BIOS timer handler to detect reuse of its live stack.
; Intel 80386 Programmer's Reference Manual, section 12.3 Debug Exceptions.
; See backlog/docs/design/firmware-and-machine-classes.md, section 3.6.
;
; DOS .COM.  Hooks INT 1Ch (the user timer tick, which SeaBIOS's INT 08h
; handler calls from its extra stack through a hop back to the interrupted
; stack) and INT 01h (single step).  The INT 1Ch hook sets TF in its return
; frame, so every instruction after it single-steps: the rest of the BIOS
; INT 08h handler, back on the BIOS's own stack.  At every step taken on a
; stack other than the interrupted program's, the INT 01h hook calls
; INT 15h AH=C0h, a BIOS service with a software interrupt entry.  This is
; the pattern a protected-mode supervisor produces when it traps a port
; access inside the BIOS timer handler and then calls the BIOS in the same
; virtual machine.  The foreground loop keeps sentinel registers and checks
; them; a corrupted BIOS frame shows up as wrong registers, a crash or a
; hang.
;
; Command tail: none - the nested call is INT 15h AH=C0h;
;   W - the nested call is INT 15h AH=86h (wait 1 ms), which itself
;       hops back to the interrupted stack to wait for the RTC IRQ;
;   R - at the first step on the BIOS stack, restore the vectors and
;       reboot through INT 19h; the next run (marker at 0:04F0) runs the
;       C0h test again, which only passes if the BIOS stack is usable.
;
; nasm -f bin -o NESTTEST.COM nesttest.asm

        cpu 386
        org 100h

start:
        mov dx, msg_start
        call puts
        ; mode from the command tail
        mov si, 81h
.arg:   lodsb
        cmp al, 13
        je .argdone
        and al, 0DFh
        cmp al, 'W'
        jne .notw
        mov byte [mode], 'W'
.notw:  cmp al, 'R'
        jne .arg
        mov byte [mode], 'R'
        jmp .arg
.argdone:
        push 0
        pop es
        cmp dword [es:4F0h], 'NR19'
        jne .nomarker
        mov dword [es:4F0h], 0
        mov byte [mode], 0
        mov dx, msg_after19
        call puts
.nomarker:

        mov ax, 3501h
        int 21h
        mov [old01], bx
        mov [old01+2], es
        mov ax, 351Ch
        int 21h
        mov [old1c], bx
        mov [old1c+2], es

        mov dx, int01
        mov ax, 2501h
        int 21h
        mov dx, int1c
        mov ax, 251Ch
        int 21h

        push 40h
        pop es
        mov ax, [es:6Ch]
        mov [t0], ax

        mov si, 1234h
        mov di, 5678h
        mov bp, 9ABCh
        mov bx, 0DEF0h
        mov cx, 0
        mov byte [armed], 1
.wait:
        cmp si, 1234h
        jne .bad
        cmp di, 5678h
        jne .bad
        cmp bp, 9ABCh
        jne .bad
        cmp bx, 0DEF0h
        jne .bad
        mov ax, [es:6Ch]
        sub ax, [t0]
        cmp ax, 6               ; arm at once, run for six ticks
        jb .wait
        jmp .done
.bad:
        mov byte [regbad], 1
.done:
        cli
        mov byte [armed], 0
        mov byte [stepping], 0
        sti
        push ds
        lds dx, [old1c]
        mov ax, 251Ch
        int 21h
        pop ds
        push ds
        lds dx, [old01]
        mov ax, 2501h
        int 21h
        pop ds

        mov dx, msg_traps
        call puts
        mov ax, [traps]
        call puthex
        mov dx, msg_nested
        call puts
        mov ax, [nested]
        call puthex
        mov dx, msg_ss
        call puts
        mov ax, [nest_ss]
        call puthex
        mov dx, msg_first
        call puts
        mov ax, [first_cs]
        call puthex
        mov dl, ':'
        call putc
        mov ax, [first_ip]
        call puthex
        mov dx, msg_last
        call puts
        mov ax, [last_cs]
        call puthex
        mov dl, ':'
        call putc
        mov ax, [last_ip]
        call puthex
        mov dx, msg_c0
        call puts
        mov ax, [c0_es]
        call puthex
        mov dl, ':'
        call putc
        mov ax, [c0_bx]
        call puthex
        mov dx, msg_crlf
        call puts

        cmp byte [regbad], 0
        jne .fail
        cmp word [nested], 0
        je .fail
        cmp byte [c0bad], 0
        jne .fail
        cmp word [waitbad], 0
        jne .fail
        mov dx, msg_pass
        call puts
        mov ax, 4C00h
        int 21h
.fail:
        mov dx, msg_fail
        call puts
        mov ax, 4C01h
        int 21h

; INT 1Ch: on the first tick after arming, start single-stepping the
; caller (the BIOS INT 08h handler) when this handler returns.
int1c:
        cmp byte [cs:armed], 1
        jne .chain
        mov byte [cs:armed], 2
        mov [cs:hop_ss], ss
        mov byte [cs:stepping], 1
        push bp
        mov bp, sp
        or word [bp+6], 0100h   ; TF in the IRET frame
        pop bp
.chain:
        jmp far [cs:old1c]

; INT 01h: count steps; on a stack other than the interrupted program's,
; call the BIOS again.
int01:
        cmp byte [cs:stepping], 1
        jne .stop
        inc word [cs:traps]
        cmp word [cs:traps], 4000
        ja .stop
        push ax
        mov ax, ss
        cmp ax, [cs:hop_ss]
        pop ax
        je .ret
        ; Nested BIOS call on the BIOS's own stack.
        push bp
        mov bp, sp
        push ax
        push bx
        push es
        mov ax, ss
        mov [cs:nest_ss], ax
        mov ax, [bp+2]
        mov [cs:last_ip], ax
        mov ax, [bp+4]
        mov [cs:last_cs], ax
        cmp word [cs:nested], 0
        jne .call
        mov [cs:first_cs], ax
        mov ax, [bp+2]
        mov [cs:first_ip], ax
.call:
        cmp byte [cs:mode], 'R'
        je .reboot
        cmp byte [cs:mode], 'W'
        je .wait
        mov ah, 0C0h
        int 15h
        jc .c0err
        cmp ah, 0
        jne .c0err
        mov [cs:c0_es], es
        mov [cs:c0_bx], bx
        jmp .c0ok
.c0err:
        mov byte [cs:c0bad], 1
        jmp .c0ok
.wait:
        cmp word [cs:nested], 0
        jne .waitcall
        mov al, 20h             ; EOI for IRQ0 so the RTC IRQ can arrive
        out 20h, al
.waitcall:
        push cx
        push dx
        xor cx, cx
        mov dx, 1000            ; 1 ms
        mov ah, 86h
        int 15h
        pop dx
        pop cx
        jnc .c0ok
        inc word [cs:waitbad]
.c0ok:
        inc word [cs:nested]
        pop es
        pop bx
        pop ax
        pop bp
.ret:
        iret
.reboot:
        ; Leave nothing of this program hooked, then boot again from the
        ; BIOS stack while the timer handler still owns it.
        xor ax, ax
        mov es, ax
        mov ax, [cs:old1c]
        mov [es:1Ch*4], ax
        mov ax, [cs:old1c+2]
        mov [es:1Ch*4+2], ax
        mov ax, [cs:old01]
        mov [es:4], ax
        mov ax, [cs:old01+2]
        mov [es:6], ax
        ; Undo DOS: every vector 00h-3Fh and 70h-77h that points into RAM
        ; goes back to the BIOS (fixed IBM entry points, else its IRET),
        ; as a DOS INT 19h handler restores what it hooked; then enter the
        ; BIOS INT 19h directly.
        xor bx, bx
.vec:   cmp word [es:bx+2], 0A000h
        jae .vnext
        mov word [es:bx], 0FF53h
        mov word [es:bx+2], 0F000h
.vnext: add bx, 4
        cmp bx, 40h*4
        jne .vchk
        mov bx, 70h*4
.vchk:  cmp bx, 78h*4
        jb .vec
        mov si, biosvec
.fix:   mov bl, [cs:si]
        cmp bl, 0FFh
        je .fixed
        xor bh, bh
        shl bx, 2
        mov ax, [cs:si+1]
        mov [es:bx], ax
        mov word [es:bx+2], 0F000h
        add si, 3
        jmp .fix
.fixed:
        mov dword [es:4F0h], 'NR19'
        mov al, 20h
        out 20h, al
        jmp 0F000h:0E6F2h
.stop:
        mov byte [cs:stepping], 0
        push bp
        mov bp, sp
        and word [bp+6], 0FEFFh ; clear TF
        pop bp
        iret

puts:                           ; DS:DX = '$'-terminated
        mov ah, 09h
        int 21h
        ret
putc:                           ; DL = char
        mov ah, 02h
        int 21h
        ret
puthex:                         ; AX
        mov cx, 4
.l:     rol ax, 4
        push ax
        and al, 0Fh
        add al, '0'
        cmp al, '9'
        jbe .d
        add al, 7
.d:     mov dl, al
        push cx
        call putc
        pop cx
        pop ax
        loop .l
        ret

msg_start  db 'NESTTEST start', 13, 10, '$'
msg_traps  db 'traps=$'
msg_nested db ' nested=$'
msg_ss     db ' ss=$'
msg_first  db 13, 10, 'first=$'
msg_last   db ' last=$'
msg_c0     db ' c0=$'
msg_crlf   db 13, 10, '$'
biosvec  db 08h
         dw 0FEA5h
         db 09h
         dw 0E987h
         db 0Eh
         dw 0EF57h
         db 11h
         dw 0F84Dh
         db 12h
         dw 0F841h
         db 13h
         dw 0E3FEh
         db 14h
         dw 0E739h
         db 15h
         dw 0F859h
         db 16h
         dw 0E82Eh
         db 17h
         dw 0EFD2h
         db 19h
         dw 0E6F2h
         db 1Ah
         dw 0FE6Eh
         db 1Eh
         dw 0EFC7h
         db 0FFh
msg_after19 db 'NESTTEST after INT 19h', 13, 10, '$'
msg_pass   db 'NESTTEST-PASS', 13, 10, '$'
msg_fail   db 'NESTTEST-FAIL', 13, 10, '$'

old01    dd 0
old1c    dd 0
t0       dw 0
hop_ss   dw 0
nest_ss  dw 0
traps    dw 0
nested   dw 0
first_cs dw 0
first_ip dw 0
last_cs  dw 0
last_ip  dw 0
c0_es    dw 0
c0_bx    dw 0
armed    db 0
stepping db 0
regbad   db 0
c0bad    db 0
mode     db 0
waitbad  dw 0
