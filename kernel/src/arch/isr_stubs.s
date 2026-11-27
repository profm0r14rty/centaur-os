// Generated mechanically from the vector table; see the comment below.
//
// Common interrupt entry for all 256 vectors. Each stub pushes a dummy
// error code when the CPU does not supply one, then the vector number,
// then jumps to one common routine that saves all GPRs into a TrapFrame.
// The Rust dispatcher receives the frame in RDI. `swapgs` is executed only
// when the interrupted CS has RPL 3, and the same test drives the reverse
// swap before `iretq`.
//
// Register/stack contract: on entry the CPU frame is at RSP; on exit all
// GPRs, RFLAGS, CS, RIP and (for ring 3) RSP/SS are restored exactly.
.section .text
.global isr_common

.macro isr_stub vector, has_error
isr_\vector:
    .if \has_error == 0
        push 0
    .endif
    push \vector
    jmp isr_common
.endm

isr_stub 0, 0
isr_stub 1, 0
isr_stub 2, 0
isr_stub 3, 0
isr_stub 4, 0
isr_stub 5, 0
isr_stub 6, 0
isr_stub 7, 0
isr_stub 8, 1
isr_stub 9, 0
isr_stub 10, 1
isr_stub 11, 1
isr_stub 12, 1
isr_stub 13, 1
isr_stub 14, 1
isr_stub 15, 0
isr_stub 16, 0
isr_stub 17, 1
isr_stub 18, 0
isr_stub 19, 0
isr_stub 20, 0
isr_stub 21, 1
isr_stub 22, 0
isr_stub 23, 0
isr_stub 24, 0
isr_stub 25, 0
isr_stub 26, 0
isr_stub 27, 0
isr_stub 28, 0
isr_stub 29, 1
isr_stub 30, 1
isr_stub 31, 0
isr_stub 32, 0
isr_stub 33, 0
isr_stub 34, 0
isr_stub 35, 0
isr_stub 36, 0
isr_stub 37, 0
isr_stub 38, 0
isr_stub 39, 0
isr_stub 40, 0
isr_stub 41, 0
isr_stub 42, 0
isr_stub 43, 0
isr_stub 44, 0
isr_stub 45, 0
isr_stub 46, 0
isr_stub 47, 0
isr_stub 48, 0
isr_stub 49, 0
isr_stub 50, 0
isr_stub 51, 0
isr_stub 52, 0
isr_stub 53, 0
isr_stub 54, 0
isr_stub 55, 0
isr_stub 56, 0
isr_stub 57, 0
isr_stub 58, 0
isr_stub 59, 0
isr_stub 60, 0
isr_stub 61, 0
isr_stub 62, 0
isr_stub 63, 0
isr_stub 64, 0
isr_stub 65, 0
isr_stub 66, 0
isr_stub 67, 0
isr_stub 68, 0
isr_stub 69, 0
isr_stub 70, 0
isr_stub 71, 0
isr_stub 72, 0
isr_stub 73, 0
isr_stub 74, 0
isr_stub 75, 0
isr_stub 76, 0
isr_stub 77, 0
isr_stub 78, 0
isr_stub 79, 0
isr_stub 80, 0
isr_stub 81, 0
isr_stub 82, 0
isr_stub 83, 0
isr_stub 84, 0
isr_stub 85, 0
isr_stub 86, 0
isr_stub 87, 0
isr_stub 88, 0
isr_stub 89, 0
isr_stub 90, 0
isr_stub 91, 0
isr_stub 92, 0
isr_stub 93, 0
isr_stub 94, 0
isr_stub 95, 0
isr_stub 96, 0
isr_stub 97, 0
isr_stub 98, 0
isr_stub 99, 0
isr_stub 100, 0
isr_stub 101, 0
isr_stub 102, 0
isr_stub 103, 0
isr_stub 104, 0
isr_stub 105, 0
isr_stub 106, 0
isr_stub 107, 0
isr_stub 108, 0
isr_stub 109, 0
isr_stub 110, 0
isr_stub 111, 0
isr_stub 112, 0
isr_stub 113, 0
isr_stub 114, 0
isr_stub 115, 0
isr_stub 116, 0
isr_stub 117, 0
isr_stub 118, 0
isr_stub 119, 0
isr_stub 120, 0
isr_stub 121, 0
isr_stub 122, 0
isr_stub 123, 0
isr_stub 124, 0
isr_stub 125, 0
isr_stub 126, 0
isr_stub 127, 0
isr_stub 128, 0
isr_stub 129, 0
isr_stub 130, 0
isr_stub 131, 0
isr_stub 132, 0
isr_stub 133, 0
isr_stub 134, 0
isr_stub 135, 0
isr_stub 136, 0
isr_stub 137, 0
isr_stub 138, 0
isr_stub 139, 0
isr_stub 140, 0
isr_stub 141, 0
isr_stub 142, 0
isr_stub 143, 0
isr_stub 144, 0
isr_stub 145, 0
isr_stub 146, 0
isr_stub 147, 0
isr_stub 148, 0
isr_stub 149, 0
isr_stub 150, 0
isr_stub 151, 0
isr_stub 152, 0
isr_stub 153, 0
isr_stub 154, 0
isr_stub 155, 0
isr_stub 156, 0
isr_stub 157, 0
isr_stub 158, 0
isr_stub 159, 0
isr_stub 160, 0
isr_stub 161, 0
isr_stub 162, 0
isr_stub 163, 0
isr_stub 164, 0
isr_stub 165, 0
isr_stub 166, 0
isr_stub 167, 0
isr_stub 168, 0
isr_stub 169, 0
isr_stub 170, 0
isr_stub 171, 0
isr_stub 172, 0
isr_stub 173, 0
isr_stub 174, 0
isr_stub 175, 0
isr_stub 176, 0
isr_stub 177, 0
isr_stub 178, 0
isr_stub 179, 0
isr_stub 180, 0
isr_stub 181, 0
isr_stub 182, 0
isr_stub 183, 0
isr_stub 184, 0
isr_stub 185, 0
isr_stub 186, 0
isr_stub 187, 0
isr_stub 188, 0
isr_stub 189, 0
isr_stub 190, 0
isr_stub 191, 0
isr_stub 192, 0
isr_stub 193, 0
isr_stub 194, 0
isr_stub 195, 0
isr_stub 196, 0
isr_stub 197, 0
isr_stub 198, 0
isr_stub 199, 0
isr_stub 200, 0
isr_stub 201, 0
isr_stub 202, 0
isr_stub 203, 0
isr_stub 204, 0
isr_stub 205, 0
isr_stub 206, 0
isr_stub 207, 0
isr_stub 208, 0
isr_stub 209, 0
isr_stub 210, 0
isr_stub 211, 0
isr_stub 212, 0
isr_stub 213, 0
isr_stub 214, 0
isr_stub 215, 0
isr_stub 216, 0
isr_stub 217, 0
isr_stub 218, 0
isr_stub 219, 0
isr_stub 220, 0
isr_stub 221, 0
isr_stub 222, 0
isr_stub 223, 0
isr_stub 224, 0
isr_stub 225, 0
isr_stub 226, 0
isr_stub 227, 0
isr_stub 228, 0
isr_stub 229, 0
isr_stub 230, 0
isr_stub 231, 0
isr_stub 232, 0
isr_stub 233, 0
isr_stub 234, 0
isr_stub 235, 0
isr_stub 236, 0
isr_stub 237, 0
isr_stub 238, 0
isr_stub 239, 0
isr_stub 240, 0
isr_stub 241, 0
isr_stub 242, 0
isr_stub 243, 0
isr_stub 244, 0
isr_stub 245, 0
isr_stub 246, 0
isr_stub 247, 0
isr_stub 248, 0
isr_stub 249, 0
isr_stub 250, 0
isr_stub 251, 0
isr_stub 252, 0
isr_stub 253, 0
isr_stub 254, 0
isr_stub 255, 0

isr_common:
    cld
    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov rdi, rsp
    test byte ptr [rsp + 144], 3
    jz 1f
    swapgs
1:
    mov rbp, rsp
    and rsp, -16
    call trap_dispatch
    mov rsp, rbp
    test byte ptr [rsp + 144], 3
    jz 2f
    swapgs
2:
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16
    iretq

.section .rodata
.global ISR_TABLE
.align 8
ISR_TABLE:
    .quad isr_0
    .quad isr_1
    .quad isr_2
    .quad isr_3
    .quad isr_4
    .quad isr_5
    .quad isr_6
    .quad isr_7
    .quad isr_8
    .quad isr_9
    .quad isr_10
    .quad isr_11
    .quad isr_12
    .quad isr_13
    .quad isr_14
    .quad isr_15
    .quad isr_16
    .quad isr_17
    .quad isr_18
    .quad isr_19
    .quad isr_20
    .quad isr_21
    .quad isr_22
    .quad isr_23
    .quad isr_24
    .quad isr_25
    .quad isr_26
    .quad isr_27
    .quad isr_28
    .quad isr_29
    .quad isr_30
    .quad isr_31
    .quad isr_32
    .quad isr_33
    .quad isr_34
    .quad isr_35
    .quad isr_36
    .quad isr_37
    .quad isr_38
    .quad isr_39
    .quad isr_40
    .quad isr_41
    .quad isr_42
    .quad isr_43
    .quad isr_44
    .quad isr_45
    .quad isr_46
    .quad isr_47
    .quad isr_48
    .quad isr_49
    .quad isr_50
    .quad isr_51
    .quad isr_52
    .quad isr_53
    .quad isr_54
    .quad isr_55
    .quad isr_56
    .quad isr_57
    .quad isr_58
    .quad isr_59
    .quad isr_60
    .quad isr_61
    .quad isr_62
    .quad isr_63
    .quad isr_64
    .quad isr_65
    .quad isr_66
    .quad isr_67
    .quad isr_68
    .quad isr_69
    .quad isr_70
    .quad isr_71
    .quad isr_72
    .quad isr_73
    .quad isr_74
    .quad isr_75
    .quad isr_76
    .quad isr_77
    .quad isr_78
    .quad isr_79
    .quad isr_80
    .quad isr_81
    .quad isr_82
    .quad isr_83
    .quad isr_84
    .quad isr_85
    .quad isr_86
    .quad isr_87
    .quad isr_88
    .quad isr_89
    .quad isr_90
    .quad isr_91
    .quad isr_92
    .quad isr_93
    .quad isr_94
    .quad isr_95
    .quad isr_96
    .quad isr_97
    .quad isr_98
    .quad isr_99
    .quad isr_100
    .quad isr_101
    .quad isr_102
    .quad isr_103
    .quad isr_104
    .quad isr_105
    .quad isr_106
    .quad isr_107
    .quad isr_108
    .quad isr_109
    .quad isr_110
    .quad isr_111
    .quad isr_112
    .quad isr_113
    .quad isr_114
    .quad isr_115
    .quad isr_116
    .quad isr_117
    .quad isr_118
    .quad isr_119
    .quad isr_120
    .quad isr_121
    .quad isr_122
    .quad isr_123
    .quad isr_124
    .quad isr_125
    .quad isr_126
    .quad isr_127
    .quad isr_128
    .quad isr_129
    .quad isr_130
    .quad isr_131
    .quad isr_132
    .quad isr_133
    .quad isr_134
    .quad isr_135
    .quad isr_136
    .quad isr_137
    .quad isr_138
    .quad isr_139
    .quad isr_140
    .quad isr_141
    .quad isr_142
    .quad isr_143
    .quad isr_144
    .quad isr_145
    .quad isr_146
    .quad isr_147
    .quad isr_148
    .quad isr_149
    .quad isr_150
    .quad isr_151
    .quad isr_152
    .quad isr_153
    .quad isr_154
    .quad isr_155
    .quad isr_156
    .quad isr_157
    .quad isr_158
    .quad isr_159
    .quad isr_160
    .quad isr_161
    .quad isr_162
    .quad isr_163
    .quad isr_164
    .quad isr_165
    .quad isr_166
    .quad isr_167
    .quad isr_168
    .quad isr_169
    .quad isr_170
    .quad isr_171
    .quad isr_172
    .quad isr_173
    .quad isr_174
    .quad isr_175
    .quad isr_176
    .quad isr_177
    .quad isr_178
    .quad isr_179
    .quad isr_180
    .quad isr_181
    .quad isr_182
    .quad isr_183
    .quad isr_184
    .quad isr_185
    .quad isr_186
    .quad isr_187
    .quad isr_188
    .quad isr_189
    .quad isr_190
    .quad isr_191
    .quad isr_192
    .quad isr_193
    .quad isr_194
    .quad isr_195
    .quad isr_196
    .quad isr_197
    .quad isr_198
    .quad isr_199
    .quad isr_200
    .quad isr_201
    .quad isr_202
    .quad isr_203
    .quad isr_204
    .quad isr_205
    .quad isr_206
    .quad isr_207
    .quad isr_208
    .quad isr_209
    .quad isr_210
    .quad isr_211
    .quad isr_212
    .quad isr_213
    .quad isr_214
    .quad isr_215
    .quad isr_216
    .quad isr_217
    .quad isr_218
    .quad isr_219
    .quad isr_220
    .quad isr_221
    .quad isr_222
    .quad isr_223
    .quad isr_224
    .quad isr_225
    .quad isr_226
    .quad isr_227
    .quad isr_228
    .quad isr_229
    .quad isr_230
    .quad isr_231
    .quad isr_232
    .quad isr_233
    .quad isr_234
    .quad isr_235
    .quad isr_236
    .quad isr_237
    .quad isr_238
    .quad isr_239
    .quad isr_240
    .quad isr_241
    .quad isr_242
    .quad isr_243
    .quad isr_244
    .quad isr_245
    .quad isr_246
    .quad isr_247
    .quad isr_248
    .quad isr_249
    .quad isr_250
    .quad isr_251
    .quad isr_252
    .quad isr_253
    .quad isr_254
    .quad isr_255

.section .note.GNU-stack,"",@progbits
