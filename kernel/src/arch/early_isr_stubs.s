// Early-boot exception stubs installed before the real IDT exists.
//
// Every vector has its own stub so the handler can print the vector number.
// Stubs push a dummy error code when the CPU does not supply one, then the
// vector, and enter `early_isr_common`. The common entry forwards vector,
// error code, RIP and CR2 to the Rust `early_exception` function, which
// prints them on COM1 and halts. Interrupt gates clear IF, so no nesting is
// possible. Register/stack contract: the CPU frame is at RSP on entry; the
// two pushes are undone only implicitly because the handler never returns.

.section .text
.global early_isr_common

.macro early_stub vector, has_error
early_isr_\vector:
    .if \has_error == 0
        push 0
    .endif
    push \vector
    jmp early_isr_common
.endm

early_stub 0, 0
early_stub 1, 0
early_stub 2, 0
early_stub 3, 0
early_stub 4, 0
early_stub 5, 0
early_stub 6, 0
early_stub 7, 0
early_stub 8, 1
early_stub 9, 0
early_stub 10, 1
early_stub 11, 1
early_stub 12, 1
early_stub 13, 1
early_stub 14, 1
early_stub 15, 0
early_stub 16, 0
early_stub 17, 1
early_stub 18, 0
early_stub 19, 0
early_stub 20, 0
early_stub 21, 1
early_stub 22, 0
early_stub 23, 0
early_stub 24, 0
early_stub 25, 0
early_stub 26, 0
early_stub 27, 0
early_stub 28, 0
early_stub 29, 1
early_stub 30, 1
early_stub 31, 0
early_stub 32, 0
early_stub 33, 0
early_stub 34, 0
early_stub 35, 0
early_stub 36, 0
early_stub 37, 0
early_stub 38, 0
early_stub 39, 0
early_stub 40, 0
early_stub 41, 0
early_stub 42, 0
early_stub 43, 0
early_stub 44, 0
early_stub 45, 0
early_stub 46, 0
early_stub 47, 0
early_stub 48, 0
early_stub 49, 0
early_stub 50, 0
early_stub 51, 0
early_stub 52, 0
early_stub 53, 0
early_stub 54, 0
early_stub 55, 0
early_stub 56, 0
early_stub 57, 0
early_stub 58, 0
early_stub 59, 0
early_stub 60, 0
early_stub 61, 0
early_stub 62, 0
early_stub 63, 0
early_stub 64, 0
early_stub 65, 0
early_stub 66, 0
early_stub 67, 0
early_stub 68, 0
early_stub 69, 0
early_stub 70, 0
early_stub 71, 0
early_stub 72, 0
early_stub 73, 0
early_stub 74, 0
early_stub 75, 0
early_stub 76, 0
early_stub 77, 0
early_stub 78, 0
early_stub 79, 0
early_stub 80, 0
early_stub 81, 0
early_stub 82, 0
early_stub 83, 0
early_stub 84, 0
early_stub 85, 0
early_stub 86, 0
early_stub 87, 0
early_stub 88, 0
early_stub 89, 0
early_stub 90, 0
early_stub 91, 0
early_stub 92, 0
early_stub 93, 0
early_stub 94, 0
early_stub 95, 0
early_stub 96, 0
early_stub 97, 0
early_stub 98, 0
early_stub 99, 0
early_stub 100, 0
early_stub 101, 0
early_stub 102, 0
early_stub 103, 0
early_stub 104, 0
early_stub 105, 0
early_stub 106, 0
early_stub 107, 0
early_stub 108, 0
early_stub 109, 0
early_stub 110, 0
early_stub 111, 0
early_stub 112, 0
early_stub 113, 0
early_stub 114, 0
early_stub 115, 0
early_stub 116, 0
early_stub 117, 0
early_stub 118, 0
early_stub 119, 0
early_stub 120, 0
early_stub 121, 0
early_stub 122, 0
early_stub 123, 0
early_stub 124, 0
early_stub 125, 0
early_stub 126, 0
early_stub 127, 0
early_stub 128, 0
early_stub 129, 0
early_stub 130, 0
early_stub 131, 0
early_stub 132, 0
early_stub 133, 0
early_stub 134, 0
early_stub 135, 0
early_stub 136, 0
early_stub 137, 0
early_stub 138, 0
early_stub 139, 0
early_stub 140, 0
early_stub 141, 0
early_stub 142, 0
early_stub 143, 0
early_stub 144, 0
early_stub 145, 0
early_stub 146, 0
early_stub 147, 0
early_stub 148, 0
early_stub 149, 0
early_stub 150, 0
early_stub 151, 0
early_stub 152, 0
early_stub 153, 0
early_stub 154, 0
early_stub 155, 0
early_stub 156, 0
early_stub 157, 0
early_stub 158, 0
early_stub 159, 0
early_stub 160, 0
early_stub 161, 0
early_stub 162, 0
early_stub 163, 0
early_stub 164, 0
early_stub 165, 0
early_stub 166, 0
early_stub 167, 0
early_stub 168, 0
early_stub 169, 0
early_stub 170, 0
early_stub 171, 0
early_stub 172, 0
early_stub 173, 0
early_stub 174, 0
early_stub 175, 0
early_stub 176, 0
early_stub 177, 0
early_stub 178, 0
early_stub 179, 0
early_stub 180, 0
early_stub 181, 0
early_stub 182, 0
early_stub 183, 0
early_stub 184, 0
early_stub 185, 0
early_stub 186, 0
early_stub 187, 0
early_stub 188, 0
early_stub 189, 0
early_stub 190, 0
early_stub 191, 0
early_stub 192, 0
early_stub 193, 0
early_stub 194, 0
early_stub 195, 0
early_stub 196, 0
early_stub 197, 0
early_stub 198, 0
early_stub 199, 0
early_stub 200, 0
early_stub 201, 0
early_stub 202, 0
early_stub 203, 0
early_stub 204, 0
early_stub 205, 0
early_stub 206, 0
early_stub 207, 0
early_stub 208, 0
early_stub 209, 0
early_stub 210, 0
early_stub 211, 0
early_stub 212, 0
early_stub 213, 0
early_stub 214, 0
early_stub 215, 0
early_stub 216, 0
early_stub 217, 0
early_stub 218, 0
early_stub 219, 0
early_stub 220, 0
early_stub 221, 0
early_stub 222, 0
early_stub 223, 0
early_stub 224, 0
early_stub 225, 0
early_stub 226, 0
early_stub 227, 0
early_stub 228, 0
early_stub 229, 0
early_stub 230, 0
early_stub 231, 0
early_stub 232, 0
early_stub 233, 0
early_stub 234, 0
early_stub 235, 0
early_stub 236, 0
early_stub 237, 0
early_stub 238, 0
early_stub 239, 0
early_stub 240, 0
early_stub 241, 0
early_stub 242, 0
early_stub 243, 0
early_stub 244, 0
early_stub 245, 0
early_stub 246, 0
early_stub 247, 0
early_stub 248, 0
early_stub 249, 0
early_stub 250, 0
early_stub 251, 0
early_stub 252, 0
early_stub 253, 0
early_stub 254, 0
early_stub 255, 0

early_isr_common:
    mov rdi, [rsp]
    mov rsi, [rsp + 8]
    mov rdx, [rsp + 16]
    mov rcx, cr2
    sub rsp, 8
    call early_exception
1:
    cli
    hlt
    jmp 1b

.section .rodata
.global EARLY_ISR_TABLE
.balign 8
EARLY_ISR_TABLE:
    .quad early_isr_0
    .quad early_isr_1
    .quad early_isr_2
    .quad early_isr_3
    .quad early_isr_4
    .quad early_isr_5
    .quad early_isr_6
    .quad early_isr_7
    .quad early_isr_8
    .quad early_isr_9
    .quad early_isr_10
    .quad early_isr_11
    .quad early_isr_12
    .quad early_isr_13
    .quad early_isr_14
    .quad early_isr_15
    .quad early_isr_16
    .quad early_isr_17
    .quad early_isr_18
    .quad early_isr_19
    .quad early_isr_20
    .quad early_isr_21
    .quad early_isr_22
    .quad early_isr_23
    .quad early_isr_24
    .quad early_isr_25
    .quad early_isr_26
    .quad early_isr_27
    .quad early_isr_28
    .quad early_isr_29
    .quad early_isr_30
    .quad early_isr_31
    .quad early_isr_32
    .quad early_isr_33
    .quad early_isr_34
    .quad early_isr_35
    .quad early_isr_36
    .quad early_isr_37
    .quad early_isr_38
    .quad early_isr_39
    .quad early_isr_40
    .quad early_isr_41
    .quad early_isr_42
    .quad early_isr_43
    .quad early_isr_44
    .quad early_isr_45
    .quad early_isr_46
    .quad early_isr_47
    .quad early_isr_48
    .quad early_isr_49
    .quad early_isr_50
    .quad early_isr_51
    .quad early_isr_52
    .quad early_isr_53
    .quad early_isr_54
    .quad early_isr_55
    .quad early_isr_56
    .quad early_isr_57
    .quad early_isr_58
    .quad early_isr_59
    .quad early_isr_60
    .quad early_isr_61
    .quad early_isr_62
    .quad early_isr_63
    .quad early_isr_64
    .quad early_isr_65
    .quad early_isr_66
    .quad early_isr_67
    .quad early_isr_68
    .quad early_isr_69
    .quad early_isr_70
    .quad early_isr_71
    .quad early_isr_72
    .quad early_isr_73
    .quad early_isr_74
    .quad early_isr_75
    .quad early_isr_76
    .quad early_isr_77
    .quad early_isr_78
    .quad early_isr_79
    .quad early_isr_80
    .quad early_isr_81
    .quad early_isr_82
    .quad early_isr_83
    .quad early_isr_84
    .quad early_isr_85
    .quad early_isr_86
    .quad early_isr_87
    .quad early_isr_88
    .quad early_isr_89
    .quad early_isr_90
    .quad early_isr_91
    .quad early_isr_92
    .quad early_isr_93
    .quad early_isr_94
    .quad early_isr_95
    .quad early_isr_96
    .quad early_isr_97
    .quad early_isr_98
    .quad early_isr_99
    .quad early_isr_100
    .quad early_isr_101
    .quad early_isr_102
    .quad early_isr_103
    .quad early_isr_104
    .quad early_isr_105
    .quad early_isr_106
    .quad early_isr_107
    .quad early_isr_108
    .quad early_isr_109
    .quad early_isr_110
    .quad early_isr_111
    .quad early_isr_112
    .quad early_isr_113
    .quad early_isr_114
    .quad early_isr_115
    .quad early_isr_116
    .quad early_isr_117
    .quad early_isr_118
    .quad early_isr_119
    .quad early_isr_120
    .quad early_isr_121
    .quad early_isr_122
    .quad early_isr_123
    .quad early_isr_124
    .quad early_isr_125
    .quad early_isr_126
    .quad early_isr_127
    .quad early_isr_128
    .quad early_isr_129
    .quad early_isr_130
    .quad early_isr_131
    .quad early_isr_132
    .quad early_isr_133
    .quad early_isr_134
    .quad early_isr_135
    .quad early_isr_136
    .quad early_isr_137
    .quad early_isr_138
    .quad early_isr_139
    .quad early_isr_140
    .quad early_isr_141
    .quad early_isr_142
    .quad early_isr_143
    .quad early_isr_144
    .quad early_isr_145
    .quad early_isr_146
    .quad early_isr_147
    .quad early_isr_148
    .quad early_isr_149
    .quad early_isr_150
    .quad early_isr_151
    .quad early_isr_152
    .quad early_isr_153
    .quad early_isr_154
    .quad early_isr_155
    .quad early_isr_156
    .quad early_isr_157
    .quad early_isr_158
    .quad early_isr_159
    .quad early_isr_160
    .quad early_isr_161
    .quad early_isr_162
    .quad early_isr_163
    .quad early_isr_164
    .quad early_isr_165
    .quad early_isr_166
    .quad early_isr_167
    .quad early_isr_168
    .quad early_isr_169
    .quad early_isr_170
    .quad early_isr_171
    .quad early_isr_172
    .quad early_isr_173
    .quad early_isr_174
    .quad early_isr_175
    .quad early_isr_176
    .quad early_isr_177
    .quad early_isr_178
    .quad early_isr_179
    .quad early_isr_180
    .quad early_isr_181
    .quad early_isr_182
    .quad early_isr_183
    .quad early_isr_184
    .quad early_isr_185
    .quad early_isr_186
    .quad early_isr_187
    .quad early_isr_188
    .quad early_isr_189
    .quad early_isr_190
    .quad early_isr_191
    .quad early_isr_192
    .quad early_isr_193
    .quad early_isr_194
    .quad early_isr_195
    .quad early_isr_196
    .quad early_isr_197
    .quad early_isr_198
    .quad early_isr_199
    .quad early_isr_200
    .quad early_isr_201
    .quad early_isr_202
    .quad early_isr_203
    .quad early_isr_204
    .quad early_isr_205
    .quad early_isr_206
    .quad early_isr_207
    .quad early_isr_208
    .quad early_isr_209
    .quad early_isr_210
    .quad early_isr_211
    .quad early_isr_212
    .quad early_isr_213
    .quad early_isr_214
    .quad early_isr_215
    .quad early_isr_216
    .quad early_isr_217
    .quad early_isr_218
    .quad early_isr_219
    .quad early_isr_220
    .quad early_isr_221
    .quad early_isr_222
    .quad early_isr_223
    .quad early_isr_224
    .quad early_isr_225
    .quad early_isr_226
    .quad early_isr_227
    .quad early_isr_228
    .quad early_isr_229
    .quad early_isr_230
    .quad early_isr_231
    .quad early_isr_232
    .quad early_isr_233
    .quad early_isr_234
    .quad early_isr_235
    .quad early_isr_236
    .quad early_isr_237
    .quad early_isr_238
    .quad early_isr_239
    .quad early_isr_240
    .quad early_isr_241
    .quad early_isr_242
    .quad early_isr_243
    .quad early_isr_244
    .quad early_isr_245
    .quad early_isr_246
    .quad early_isr_247
    .quad early_isr_248
    .quad early_isr_249
    .quad early_isr_250
    .quad early_isr_251
    .quad early_isr_252
    .quad early_isr_253
    .quad early_isr_254
    .quad early_isr_255
