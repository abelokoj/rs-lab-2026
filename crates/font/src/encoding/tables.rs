//! Code tables. Each line is a starting code, then the glyph names of the codes from there on.

/// Adobe standard Latin encoding, PDF 32000 table D.2.
pub(super) const STANDARD: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quoteright parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore quoteleft a b c d e f g h i
106 j k l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
161 exclamdown cent sterling fraction yen florin section currency quotesingle quotedblleft
171 guillemotleft guilsinglleft guilsinglright fi fl
177 endash dagger daggerdbl periodcentered
182 paragraph bullet quotesinglbase quotedblbase quotedblright guillemotright ellipsis
189 perthousand
191 questiondown
193 grave acute circumflex tilde macron breve dotaccent dieresis
202 ring cedilla
205 hungarumlaut ogonek caron emdash
225 AE
227 ordfeminine
232 Lslash Oslash OE ordmasculine
241 ae
245 dotlessi
248 lslash oslash oe germandbls
";

/// Mac OS Roman as PDF defines it, table D.2.
pub(super) const MAC_ROMAN: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
128 Adieresis Aring Ccedilla Eacute Ntilde Odieresis Udieresis aacute agrave acircumflex
138 adieresis atilde aring ccedilla eacute egrave ecircumflex edieresis iacute igrave
148 icircumflex idieresis ntilde oacute ograve ocircumflex odieresis otilde uacute ugrave
158 ucircumflex udieresis dagger degree cent sterling section bullet paragraph germandbls
168 registered copyright trademark acute dieresis
174 AE Oslash
177 plusminus
180 yen mu
187 ordfeminine ordmasculine
190 ae oslash questiondown exclamdown logicalnot
196 florin
199 guillemotleft guillemotright ellipsis space Agrave Atilde Otilde OE oe endash emdash
210 quotedblleft quotedblright quoteleft quoteright divide
216 ydieresis Ydieresis fraction currency guilsinglleft guilsinglright fi fl daggerdbl
225 periodcentered quotesinglbase quotedblbase perthousand Acircumflex Ecircumflex Aacute
232 Edieresis Egrave Iacute Icircumflex Idieresis Igrave Oacute Ocircumflex
241 Ograve Uacute Ucircumflex Ugrave dotlessi circumflex tilde macron breve dotaccent ring
252 cedilla hungarumlaut ogonek caron
";

/// Mac OS Roman with the additions of PDF 32000 table 115 and the 1998 euro.
pub(super) const MAC_OS_ROMAN: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
128 Adieresis Aring Ccedilla Eacute Ntilde Odieresis Udieresis aacute agrave acircumflex
138 adieresis atilde aring ccedilla eacute egrave ecircumflex edieresis iacute igrave
148 icircumflex idieresis ntilde oacute ograve ocircumflex odieresis otilde uacute ugrave
158 ucircumflex udieresis dagger degree cent sterling section bullet paragraph germandbls
168 registered copyright trademark acute dieresis notequal AE Oslash infinity plusminus
178 lessequal greaterequal yen mu partialdiff summation product pi integral ordfeminine
188 ordmasculine Omega ae oslash questiondown exclamdown logicalnot radical florin approxequal
198 Delta guillemotleft guillemotright ellipsis space Agrave Atilde Otilde OE oe endash emdash
210 quotedblleft quotedblright quoteleft quoteright divide lozenge ydieresis Ydieresis fraction
219 Euro guilsinglleft guilsinglright fi fl daggerdbl periodcentered quotesinglbase
227 quotedblbase perthousand Acircumflex Ecircumflex Aacute Edieresis Egrave Iacute Icircumflex
236 Idieresis Igrave Oacute Ocircumflex apple Ograve Uacute Ucircumflex Ugrave dotlessi
246 circumflex tilde macron breve dotaccent ring cedilla hungarumlaut ogonek caron
";

/// Expert glyphs, table D.4.
pub(super) const MAC_EXPERT: &str = "
32 space exclamsmall Hungarumlautsmall centoldstyle dollaroldstyle dollarsuperior
38 ampersandsmall Acutesmall parenleftsuperior parenrightsuperior twodotenleader onedotenleader
44 comma hyphen period fraction zerooldstyle oneoldstyle twooldstyle threeoldstyle fouroldstyle
53 fiveoldstyle sixoldstyle sevenoldstyle eightoldstyle nineoldstyle colon semicolon
61 threequartersemdash
63 questionsmall
68 Ethsmall
71 onequarter onehalf threequarters oneeighth threeeighths fiveeighths seveneighths onethird
79 twothirds
86 ff fi fl ffi ffl parenleftinferior
93 parenrightinferior Circumflexsmall hypheninferior Gravesmall Asmall Bsmall Csmall Dsmall
101 Esmall Fsmall Gsmall Hsmall Ismall Jsmall Ksmall Lsmall Msmall Nsmall Osmall Psmall Qsmall
114 Rsmall Ssmall Tsmall Usmall Vsmall Wsmall Xsmall Ysmall Zsmall colonmonetary onefitted
125 rupiah Tildesmall
129 asuperior centsuperior
135 Aacutesmall Agravesmall Acircumflexsmall Adieresissmall Atildesmall Aringsmall
141 Ccedillasmall Eacutesmall Egravesmall Ecircumflexsmall Edieresissmall Iacutesmall
147 Igravesmall Icircumflexsmall Idieresissmall Ntildesmall Oacutesmall Ogravesmall
153 Ocircumflexsmall Odieresissmall Otildesmall Uacutesmall Ugravesmall Ucircumflexsmall
159 Udieresissmall
161 eightsuperior fourinferior threeinferior sixinferior eightinferior seveninferior
167 Scaronsmall
169 centinferior twoinferior
172 Dieresissmall
174 Caronsmall osuperior fiveinferior
178 commainferior periodinferior Yacutesmall
182 dollarinferior
185 Thornsmall
187 nineinferior zeroinferior Zcaronsmall AEsmall Oslashsmall questiondownsmall oneinferior
194 Lslashsmall
201 Cedillasmall
207 OEsmall figuredash hyphensuperior
214 exclamdownsmall
216 Ydieresissmall
218 onesuperior twosuperior threesuperior foursuperior fivesuperior sixsuperior sevensuperior
225 ninesuperior zerosuperior
228 esuperior rsuperior tsuperior
233 isuperior ssuperior dsuperior
241 lsuperior Ogoneksmall Brevesmall Macronsmall bsuperior nsuperior msuperior commasuperior
249 periodsuperior Dotaccentsmall Ringsmall
";

/// Windows Latin 1, table D.2. Unused codes show a bullet, by its footnote 3.
pub(super) const WIN_ANSI: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde bullet Euro bullet
130 quotesinglbase florin quotedblbase ellipsis dagger daggerdbl circumflex perthousand Scaron
139 guilsinglleft OE bullet Zcaron bullet bullet quoteleft quoteright quotedblleft
148 quotedblright bullet endash emdash tilde trademark scaron guilsinglright oe bullet zcaron
159 Ydieresis space exclamdown cent sterling currency yen brokenbar section dieresis copyright
170 ordfeminine guillemotleft logicalnot hyphen registered macron degree plusminus twosuperior
179 threesuperior acute mu paragraph periodcentered cedilla onesuperior ordmasculine
187 guillemotright onequarter onehalf threequarters questiondown Agrave Aacute Acircumflex
195 Atilde Adieresis Aring AE Ccedilla Egrave Eacute Ecircumflex Edieresis Igrave Iacute
206 Icircumflex Idieresis Eth Ntilde Ograve Oacute Ocircumflex Otilde Odieresis multiply Oslash
217 Ugrave Uacute Ucircumflex Udieresis Yacute Thorn germandbls agrave aacute acircumflex
227 atilde adieresis aring ae ccedilla egrave eacute ecircumflex edieresis igrave iacute
238 icircumflex idieresis eth ntilde ograve oacute ocircumflex otilde odieresis divide oslash
249 ugrave uacute ucircumflex udieresis yacute thorn ydieresis
";

/// `PDFDocEncoding`, tables D.2 and D.3.
pub(super) const PDF_DOC: &str = "
24 breve caron circumflex dotaccent hungarumlaut ogonek ring tilde space exclam quotedbl
35 numbersign dollar percent ampersand quotesingle parenleft parenright asterisk plus comma
45 hyphen period slash zero one two three four five six seven eight nine colon semicolon less
61 equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W X Y Z bracketleft
92 backslash bracketright asciicircum underscore grave a b c d e f g h i j k l m n o p q r s t
117 u v w x y z braceleft bar braceright asciitilde
128 bullet dagger daggerdbl ellipsis emdash endash florin fraction guilsinglleft guilsinglright
138 minus perthousand quotedblbase quotedblleft quotedblright quoteleft quoteright
145 quotesinglbase trademark fi fl Lslash OE Scaron Ydieresis Zcaron dotlessi lslash oe scaron
158 zcaron
160 Euro exclamdown cent sterling currency yen brokenbar section dieresis copyright ordfeminine
171 guillemotleft logicalnot
174 registered macron degree plusminus twosuperior threesuperior acute mu paragraph
183 periodcentered cedilla onesuperior ordmasculine guillemotright onequarter onehalf
190 threequarters questiondown Agrave Aacute Acircumflex Atilde Adieresis Aring AE Ccedilla
200 Egrave Eacute Ecircumflex Edieresis Igrave Iacute Icircumflex Idieresis Eth Ntilde Ograve
211 Oacute Ocircumflex Otilde Odieresis multiply Oslash Ugrave Uacute Ucircumflex Udieresis
221 Yacute Thorn germandbls agrave aacute acircumflex atilde adieresis aring ae ccedilla egrave
233 eacute ecircumflex edieresis igrave iacute icircumflex idieresis eth ntilde ograve oacute
244 ocircumflex otilde odieresis divide oslash ugrave uacute ucircumflex udieresis yacute thorn
255 ydieresis
";

/// The built-in encoding of Symbol, table D.5.
pub(super) const SYMBOL: &str = "
32 space exclam universal numbersign existential percent ampersand suchthat parenleft
41 parenright asteriskmath plus comma minus period slash zero one two three four five six seven
56 eight nine colon semicolon less equal greater question congruent Alpha Beta Chi Delta
69 Epsilon Phi Gamma Eta Iota theta1 Kappa Lambda Mu Nu Omicron Pi Theta Rho Sigma Tau Upsilon
86 sigma1 Omega Xi Psi Zeta bracketleft therefore bracketright perpendicular underscore
96 radicalex alpha beta chi delta epsilon phi gamma eta iota phi1 kappa lambda mu nu omicron pi
113 theta rho sigma tau upsilon omega1 omega xi psi zeta braceleft bar braceright similar
160 Euro Upsilon1 minute lessequal fraction infinity florin club diamond heart spade arrowboth
172 arrowleft arrowup arrowright arrowdown degree plusminus second greaterequal multiply
181 proportional partialdiff bullet divide notequal equivalence approxequal ellipsis
189 arrowvertex arrowhorizex carriagereturn aleph Ifraktur Rfraktur weierstrass circlemultiply
197 circleplus emptyset intersection union propersuperset reflexsuperset notsubset propersubset
205 reflexsubset element notelement angle gradient registerserif copyrightserif trademarkserif
213 product radical dotmath logicalnot logicaland logicalor arrowdblboth arrowdblleft
221 arrowdblup arrowdblright arrowdbldown lozenge angleleft registersans copyrightsans
228 trademarksans summation parenlefttp parenleftex parenleftbt bracketlefttp bracketleftex
235 bracketleftbt bracelefttp braceleftmid braceleftbt braceex
241 angleright integral integraltp integralex integralbt parenrighttp parenrightex parenrightbt
249 bracketrighttp bracketrightex bracketrightbt bracerighttp bracerightmid bracerightbt
";

/// The built-in encoding of `ZapfDingbats`, table D.6.
pub(super) const ZAPF_DINGBATS: &str = "
32 space a1 a2 a202 a3 a4 a5 a119 a118 a117 a11 a12 a13 a14 a15 a16 a105 a17 a18 a19 a20 a21
54 a22 a23 a24 a25 a26 a27 a28 a6 a7 a8 a9 a10 a29 a30 a31 a32 a33 a34 a35 a36 a37 a38 a39 a40
78 a41 a42 a43 a44 a45 a46 a47 a48 a49 a50 a51 a52 a53 a54 a55 a56 a57 a58 a59 a60 a61 a62 a63
101 a64 a65 a66 a67 a68 a69 a70 a71 a72 a73 a74 a203 a75 a204 a76 a77 a78 a79 a81 a82 a83 a84
123 a97 a98 a99 a100
128 a89 a90 a93 a94 a91 a92 a205 a85 a206 a86 a87 a88 a95 a96
161 a101 a102 a103 a104 a106 a107 a108 a112 a111 a110 a109 a120 a121 a122 a123 a124 a125 a126
179 a127 a128 a129 a130 a131 a132 a133 a134 a135 a136 a137 a138 a139 a140 a141 a142 a143 a144
197 a145 a146 a147 a148 a149 a150 a151 a152 a153 a154 a155 a156 a157 a158 a159 a160 a161 a163
215 a164 a196 a165 a192 a166 a167 a168 a169 a170 a171 a172 a173 a162 a174 a175 a176 a177 a178
233 a179 a193 a180 a199 a181 a200 a182
241 a201 a183 a184 a197 a185 a194 a198 a186 a195 a187 a188 a189 a190 a191
";

/// Windows code page 1250, Central European.
pub(super) const WINDOWS_1250: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
128 Euro
130 quotesinglbase
132 quotedblbase ellipsis dagger daggerdbl
137 perthousand Scaron guilsinglleft Sacute Tcaron Zcaron Zacute
145 quoteleft quoteright quotedblleft quotedblright bullet endash emdash
153 trademark scaron guilsinglright sacute tcaron zcaron zacute space caron breve Lslash
164 currency Aogonek brokenbar section dieresis copyright Scedilla guillemotleft logicalnot
173 hyphen registered Zdotaccent degree plusminus ogonek lslash acute mu paragraph
183 periodcentered cedilla aogonek scedilla guillemotright Lcaron hungarumlaut lcaron
191 zdotaccent Racute Aacute Acircumflex Abreve Adieresis Lacute Cacute Ccedilla Ccaron Eacute
202 Eogonek Edieresis Ecaron Iacute Icircumflex Dcaron Dcroat Nacute Ncaron Oacute Ocircumflex
213 Ohungarumlaut Odieresis multiply Rcaron Uring Uacute Uhungarumlaut Udieresis Yacute
222 Tcommaaccent germandbls racute aacute acircumflex abreve adieresis lacute cacute ccedilla
232 ccaron eacute eogonek edieresis ecaron iacute icircumflex dcaron dcroat nacute ncaron
243 oacute ocircumflex ohungarumlaut odieresis divide rcaron uring uacute uhungarumlaut
252 udieresis yacute tcommaaccent dotaccent
";

/// Windows code page 1251, Cyrillic.
pub(super) const WINDOWS_1251: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
128 afii10051 afii10052 quotesinglbase afii10100 quotedblbase ellipsis dagger daggerdbl Euro
137 perthousand afii10058 guilsinglleft afii10059 afii10061 afii10060 afii10145 afii10099
145 quoteleft quoteright quotedblleft quotedblright bullet endash emdash
153 trademark afii10106 guilsinglright afii10107 afii10109 afii10108 afii10193 space afii10062
162 afii10110 afii10057 currency afii10050 brokenbar section afii10023 copyright afii10053
171 guillemotleft logicalnot hyphen registered afii10056 degree plusminus afii10055 afii10103
180 afii10098 mu paragraph periodcentered afii10071 afii61352 afii10101 guillemotright
188 afii10105 afii10054 afii10102 afii10104 afii10017 afii10018 afii10019 afii10020 afii10021
197 afii10022 afii10024 afii10025 afii10026 afii10027 afii10028 afii10029 afii10030 afii10031
206 afii10032 afii10033 afii10034 afii10035 afii10036 afii10037 afii10038 afii10039 afii10040
215 afii10041 afii10042 afii10043 afii10044 afii10045 afii10046 afii10047 afii10048 afii10049
224 afii10065 afii10066 afii10067 afii10068 afii10069 afii10070 afii10072 afii10073 afii10074
233 afii10075 afii10076 afii10077 afii10078 afii10079 afii10080 afii10081 afii10082 afii10083
242 afii10084 afii10085 afii10086 afii10087 afii10088 afii10089 afii10090 afii10091 afii10092
251 afii10093 afii10094 afii10095 afii10096 afii10097
";

/// Windows code page 1252, with unused codes left empty.
pub(super) const WINDOWS_1252: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
128 Euro
130 quotesinglbase florin quotedblbase ellipsis dagger daggerdbl circumflex perthousand Scaron
139 guilsinglleft OE
142 Zcaron
145 quoteleft quoteright quotedblleft quotedblright bullet endash emdash tilde trademark scaron
155 guilsinglright oe
158 zcaron Ydieresis space exclamdown cent sterling currency yen brokenbar section dieresis
169 copyright ordfeminine guillemotleft logicalnot hyphen registered macron degree plusminus
178 twosuperior threesuperior acute mu paragraph periodcentered cedilla onesuperior
186 ordmasculine guillemotright onequarter onehalf threequarters questiondown Agrave Aacute
194 Acircumflex Atilde Adieresis Aring AE Ccedilla Egrave Eacute Ecircumflex Edieresis Igrave
205 Iacute Icircumflex Idieresis Eth Ntilde Ograve Oacute Ocircumflex Otilde Odieresis multiply
216 Oslash Ugrave Uacute Ucircumflex Udieresis Yacute Thorn germandbls agrave aacute
226 acircumflex atilde adieresis aring ae ccedilla egrave eacute ecircumflex edieresis igrave
237 iacute icircumflex idieresis eth ntilde ograve oacute ocircumflex otilde odieresis divide
248 oslash ugrave uacute ucircumflex udieresis yacute thorn ydieresis
";

/// ISO 8859-1, Latin 1.
pub(super) const ISO_8859_1: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
160 space exclamdown cent sterling currency yen brokenbar section dieresis copyright
170 ordfeminine guillemotleft logicalnot hyphen registered macron degree plusminus twosuperior
179 threesuperior acute mu paragraph periodcentered cedilla onesuperior ordmasculine
187 guillemotright onequarter onehalf threequarters questiondown Agrave Aacute Acircumflex
195 Atilde Adieresis Aring AE Ccedilla Egrave Eacute Ecircumflex Edieresis Igrave Iacute
206 Icircumflex Idieresis Eth Ntilde Ograve Oacute Ocircumflex Otilde Odieresis multiply Oslash
217 Ugrave Uacute Ucircumflex Udieresis Yacute Thorn germandbls agrave aacute acircumflex
227 atilde adieresis aring ae ccedilla egrave eacute ecircumflex edieresis igrave iacute
238 icircumflex idieresis eth ntilde ograve oacute ocircumflex otilde odieresis divide oslash
249 ugrave uacute ucircumflex udieresis yacute thorn ydieresis
";

/// ISO 8859-7:2003, Greek.
pub(super) const ISO_8859_7: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
160 space quoteleft quoteright sterling Euro uni20AF brokenbar section dieresis copyright
170 ypogegrammeni guillemotleft logicalnot hyphen
175 afii00208 degree plusminus twosuperior threesuperior tonos dieresistonos Alphatonos
183 periodcentered Epsilontonos Etatonos Iotatonos guillemotright Omicrontonos onehalf
190 Upsilontonos Omegatonos iotadieresistonos Alpha Beta Gamma Deltagreek Epsilon Zeta Eta
200 Theta Iota Kappa Lambda Mu Nu Xi Omicron Pi Rho
211 Sigma Tau Upsilon Phi Chi Psi Omegagreek Iotadieresis Upsilondieresis alphatonos
221 epsilontonos etatonos iotatonos upsilondieresistonos alpha beta gamma delta epsilon zeta
231 eta theta iota kappa lambda mugreek nu xi omicron pi rho sigma1 sigma tau upsilon phi chi
248 psi omega iotadieresis upsilondieresis omicrontonos upsilontonos omegatonos
";

/// KOI8-U, Ukrainian and Russian (RFC 2319).
pub(super) const KOI8_U: &str = "
32 space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft parenright
42 asterisk plus comma hyphen period slash zero one two three four five six seven eight nine
58 colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q R S T U V W
88 X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e f g h i j k
108 l m n o p q r s t u v w x y z braceleft bar braceright asciitilde
128 SF100000 SF110000 SF010000 SF030000 SF020000 SF040000 SF080000 SF090000 SF060000 SF070000
138 SF050000 upblock dnblock block lfblock rtblock ltshade shade dkshade integraltp filledbox
149 bulletoperator radical approxequal lessequal greaterequal space integralbt degree
157 twosuperior periodcentered divide SF430000 SF240000 SF510000 afii10071 afii10101 SF390000
166 afii10103 afii10104 SF250000 SF500000 SF490000 SF380000 SF280000 afii10098 SF260000
175 SF360000 SF370000 SF420000 SF190000 afii10023 afii10053 SF230000 afii10055 afii10056
184 SF410000 SF450000 SF460000 SF400000 SF540000 afii10050 SF440000 copyright afii10096
193 afii10065 afii10066 afii10088 afii10069 afii10070 afii10086 afii10068 afii10087 afii10074
202 afii10075 afii10076 afii10077 afii10078 afii10079 afii10080 afii10081 afii10097 afii10082
211 afii10083 afii10084 afii10085 afii10072 afii10067 afii10094 afii10093 afii10073 afii10090
220 afii10095 afii10091 afii10089 afii10092 afii10048 afii10017 afii10018 afii10040 afii10021
229 afii10022 afii10038 afii10020 afii10039 afii10026 afii10027 afii10028 afii10029 afii10030
238 afii10031 afii10032 afii10033 afii10049 afii10034 afii10035 afii10036 afii10037 afii10024
247 afii10019 afii10046 afii10045 afii10025 afii10042 afii10047 afii10043 afii10041 afii10044
";

/// IBM code page 437, with the pictures it shows for control codes.
pub(super) const DOS_437: &str = "
1 smileface invsmileface heart diamond club spade bullet invbullet circle invcircle male female
13 musicalnote musicalnotedbl sun triagrt triaglf arrowupdn exclamdbl paragraph section
22 filledrect arrowupdnbse arrowup arrowdown arrowright arrowleft orthogonal arrowboth triagup
31 triagdn space exclam quotedbl numbersign dollar percent ampersand quotesingle parenleft
41 parenright asterisk plus comma hyphen period slash zero one two three four five six seven
56 eight nine colon semicolon less equal greater question at A B C D E F G H I J K L M N O P Q
82 R S T U V W X Y Z bracketleft backslash bracketright asciicircum underscore grave a b c d e
102 f g h i j k l m n o p q r s t u v w x y z braceleft bar braceright asciitilde house
128 Ccedilla udieresis eacute acircumflex adieresis agrave aring ccedilla ecircumflex edieresis
138 egrave idieresis icircumflex igrave Adieresis Aring Eacute ae AE ocircumflex odieresis
149 ograve ucircumflex ugrave ydieresis Odieresis Udieresis cent sterling yen peseta florin
160 aacute iacute oacute uacute ntilde Ntilde ordfeminine ordmasculine questiondown
169 revlogicalnot logicalnot onehalf onequarter exclamdown guillemotleft guillemotright ltshade
177 shade dkshade SF110000 SF090000 SF190000 SF200000 SF210000 SF220000 SF230000 SF240000
187 SF250000 SF260000 SF270000 SF280000 SF030000 SF020000 SF070000 SF060000 SF080000 SF100000
197 SF050000 SF360000 SF370000 SF380000 SF390000 SF400000 SF410000 SF420000 SF430000 SF440000
207 SF450000 SF460000 SF470000 SF480000 SF490000 SF500000 SF510000 SF520000 SF530000 SF540000
217 SF040000 SF010000 block dnblock lfblock rtblock upblock alpha germandbls Gamma pi Sigma
229 sigma mu tau Phi Theta Omegagreek delta infinity phi epsilon intersection equivalence
241 plusminus greaterequal lessequal integraltp integralbt divide approxequal degree
249 bulletoperator periodcentered radical nsuperior twosuperior filledbox space
";
