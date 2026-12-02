; SPDX-License-Identifier: AGPL-3.0-or-later
; Intel 80386 Programmer's Reference Manual, sections 5.2 and 10.3.
; All code and data in this fixture are project-owned. Assemble with MODE=0..3.
bits 16
org 0x8000
cli
cld
xor ax, ax
mov ds, ax
mov es, ax
mov ss, ax
mov sp, 0x7000
mov al, 2
out 0x92, al
%if MODE != 0
lgdt [gdtr]
mov eax, cr0
or al, 1
mov cr0, eax
jmp 8:protected
protected:
%if MODE >= 2
bits 32
%endif
mov ax, 16
mov ds, ax
mov es, ax
mov ss, ax
%endif
%if MODE == 3
mov edi, 0x1000
xor eax, eax
mov ecx, 2048
rep stosd
mov dword [0x1000], 0x2003
; The second linear view reaches the same physical executable page.
mov dword [0x1400], 0x2003
mov edi, 0x2000
mov eax, 3
mov ecx, 1024
.pages:
stosd
add eax, 4096
loop .pages
mov eax, 0x1000
mov cr3, eax
mov eax, cr0
or eax, 0x80000000
mov cr0, eax
%endif
%if MODE >= 2
%define A eax
%define B ebx
%define C ecx
%define S esi
%define D edi
%define WORD dword
%define DATA dd
%else
%define A ax
%define B bx
%define C cx
%define S si
%define D di
%define WORD word
%define DATA dw
%endif
mov B, 16
.round:
mov C, 10000
.warm:
call target
add [checksum], A
loop .warm
; The host stops at this port before the first patch. At most 40000 retired
; instructions so far are outside target, including the paged setup loop.
mov al, 0x53
out 0x80, al
; Patch an immediate, an absolute displacement, then an opcode in warmed code.
%if MODE == 3
mov [target + 9 + 0x40000000], B
mov dword [load + 2 + 0x40000000], data_b
mov byte [opcode + 0x40000000], 0x48
%else
mov [target + 9], B
mov WORD [load + 2], data_b
mov byte [opcode], 0x48
%endif
inc WORD [hot_data]
mov C, 10000
.changed:
call target
add [checksum], A
loop .changed
; REP writes the complete executable routine back through ordinary guest RAM.
mov S, template
mov D, target
mov C, template_end - template
rep movsb
mov C, 10000
.copied:
call target
add [checksum], A
loop .copied
dec B
jnz .round
mov word [0x500], 0x534d
hlt
align 16
target:
times 8 nop
mov A, 1
load:
add A, [data_a]
opcode:
inc A
ret
template:
times 8 nop
mov A, 7
add A, [data_a]
inc A
ret
template_end:
data_a: DATA 3
data_b: DATA 19
hot_data: DATA 0
checksum: DATA 0
%if MODE != 0
align 8
gdt:
dq 0
%if MODE == 1
dq 0x00009a000000ffff
dq 0x000092000000ffff
%else
dq 0x00cf9a000000ffff
dq 0x00cf92000000ffff
%endif
gdt_end:
gdtr:
dw gdt_end-gdt-1
dd gdt
%endif
