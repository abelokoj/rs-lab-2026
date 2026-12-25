/*
 * Prints MuPDF's answers for things that no mutool command shows.
 *
 *   probe FILE              answers the questions in FILE, one on each line
 *   probe draw FILE OUTPUT  draws the shapes in FILE through a display list, as a PAM image
 *
 * `rupdf-parity probe` answers the same questions for RuPDF. docs/design/parity-tool.md
 * describes both kinds of file. tools/oracle/build.sh compiles this.
 */

#include <mupdf/fitz.h>
#include <mupdf/pdf.h>

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

enum { MAX_LINE = 65536, MAX_WORDS = 64 };

static void fail(const char *message, const char *detail)
{
	fprintf(stderr, "probe: %s: %s\n", message, detail);
	exit(1);
}

/* Splits a line in place. Returns the number of words. */
static int split(char *line, char **words)
{
	int count = 0;
	char *word = strtok(line, " \t\r\n");
	while (word)
	{
		if (count == MAX_WORDS)
			fail("too many words", word);
		words[count++] = word;
		word = strtok(NULL, " \t\r\n");
	}
	return count;
}

/* Reads exactly `count` numbers after the first word. */
static void numbers(char **words, int found, float *out, int count)
{
	int i;
	if (found != count + 1)
		fail("wrong number of arguments", words[0]);
	for (i = 0; i < count; i++)
	{
		char *end;
		out[i] = strtof(words[i + 1], &end);
		if (*end || end == words[i + 1])
			fail("not a number", words[i + 1]);
	}
}

/* Reads hexadecimal digits; "-" stands for no bytes. */
static size_t hex(const char *text, unsigned char *out)
{
	size_t i, length = strlen(text) / 2;
	if (!strcmp(text, "-"))
		return 0;
	if (strlen(text) % 2)
		fail("odd number of digits", text);
	for (i = 0; i < length; i++)
	{
		unsigned int byte;
		if (sscanf(text + 2 * i, "%2x", &byte) != 1)
			fail("not hexadecimal", text);
		out[i] = (unsigned char)byte;
	}
	return length;
}

static void print_hex(const unsigned char *bytes, size_t length)
{
	size_t i;
	for (i = 0; i < length; i++)
		printf("%02x", bytes[i]);
}

static void print_floats(const float *values, int count)
{
	int i;
	/* Adding zero turns negative zero into zero. */
	for (i = 0; i < count; i++)
		printf(i ? " %.4f" : "%.4f", values[i] + 0.0f);
}

static void print_matrix(fz_matrix m)
{
	float values[6] = { m.a, m.b, m.c, m.d, m.e, m.f };
	print_floats(values, 6);
}

static void answer_real(fz_context *ctx, const char *text)
{
	fz_stream *stream = fz_open_memory(ctx, (const unsigned char *)text, strlen(text));
	pdf_lexbuf buffer;
	pdf_token token = PDF_TOK_ERROR;
	float value = 0;

	fz_var(token);
	pdf_lexbuf_init(ctx, &buffer, PDF_LEXBUF_SMALL);
	fz_try(ctx)
		token = pdf_lex(ctx, stream, &buffer);
	fz_catch(ctx)
		fz_report_error(ctx);
	if (token == PDF_TOK_INT)
		value = (float)buffer.i;
	else if (token == PDF_TOK_REAL)
		value = buffer.f;
	if (token == PDF_TOK_INT || token == PDF_TOK_REAL)
		print_floats(&value, 1);
	else
		printf("none");
	pdf_lexbuf_fin(ctx, &buffer);
	fz_drop_stream(ctx, stream);
}

static void answer(fz_context *ctx, char **words, int count)
{
	static unsigned char a[MAX_LINE], b[MAX_LINE], out[MAX_LINE];
	const char *question = words[0];
	unsigned char digest[64];
	float n[12];

	if (!strcmp(question, "real") && count == 2)
		answer_real(ctx, words[1]);
	else if (!strcmp(question, "print") && count == 2)
	{
		char text[100];
		fz_snprintf(text, sizeof text, "%g", strtof(words[1], NULL));
		printf("%s", text);
	}
	else if (!strcmp(question, "round"))
	{
		fz_irect r;
		numbers(words, count, n, 4);
		r = fz_irect_from_rect(fz_make_rect(n[0], n[1], n[2], n[3]));
		printf("%d %d %d %d", r.x0, r.y0, r.x1, r.y1);
	}
	else if (!strcmp(question, "map"))
	{
		fz_rect r;
		float sides[4];
		numbers(words, count, n, 10);
		r = fz_transform_rect(fz_make_rect(n[6], n[7], n[8], n[9]),
			fz_make_matrix(n[0], n[1], n[2], n[3], n[4], n[5]));
		sides[0] = r.x0; sides[1] = r.y0; sides[2] = r.x1; sides[3] = r.y1;
		print_floats(sides, 4);
	}
	else if (!strcmp(question, "concat"))
	{
		numbers(words, count, n, 12);
		print_matrix(fz_concat(fz_make_matrix(n[0], n[1], n[2], n[3], n[4], n[5]),
			fz_make_matrix(n[6], n[7], n[8], n[9], n[10], n[11])));
	}
	else if (!strcmp(question, "invert"))
	{
		fz_matrix inverse;
		numbers(words, count, n, 6);
		if (fz_try_invert_matrix(&inverse, fz_make_matrix(n[0], n[1], n[2], n[3], n[4], n[5])))
			printf("none");
		else
			print_matrix(inverse);
	}
	else if (!strcmp(question, "md5") && count == 2)
	{
		fz_md5 state;
		fz_md5_init(&state);
		fz_md5_update(&state, a, hex(words[1], a));
		fz_md5_final(&state, digest);
		print_hex(digest, 16);
	}
	else if (!strcmp(question, "sha256") && count == 2)
	{
		fz_sha256 state;
		fz_sha256_init(&state);
		fz_sha256_update(&state, a, hex(words[1], a));
		fz_sha256_final(&state, digest);
		print_hex(digest, 32);
	}
	else if (!strcmp(question, "sha384") && count == 2)
	{
		fz_sha384 state;
		fz_sha384_init(&state);
		fz_sha384_update(&state, a, hex(words[1], a));
		fz_sha384_final(&state, digest);
		print_hex(digest, 48);
	}
	else if (!strcmp(question, "sha512") && count == 2)
	{
		fz_sha512 state;
		fz_sha512_init(&state);
		fz_sha512_update(&state, a, hex(words[1], a));
		fz_sha512_final(&state, digest);
		print_hex(digest, 64);
	}
	else if (!strcmp(question, "rc4") && count == 3)
	{
		fz_arc4 state;
		size_t length = hex(words[2], b);
		fz_arc4_init(&state, a, hex(words[1], a));
		fz_arc4_encrypt(&state, out, b, length);
		fz_arc4_final(&state);
		print_hex(out, length);
	}
	else if (!strcmp(question, "aes") && count == 4)
	{
		/* Decrypts whole blocks in CBC mode, without padding. */
		fz_aes state;
		unsigned char iv[MAX_LINE / 2];
		size_t key_length = hex(words[1], a);
		size_t length = hex(words[3], b);
		if (hex(words[2], iv) != 16 || length % 16)
			fail("not whole blocks", words[3]);
		if (fz_aes_setkey_dec(&state, a, (int)key_length * 8))
			fail("bad key", words[1]);
		fz_aes_crypt_cbc(&state, FZ_AES_DECRYPT, length, iv, b, out);
		print_hex(out, length);
	}
	else if (!strcmp(question, "compare") && count == 3)
	{
		int order = fz_strverscmp(words[1], words[2]);
		printf("%d", (order > 0) - (order < 0));
	}
	else
		fail("unknown question", question);
}

static FILE *open_script(const char *path)
{
	FILE *file = fopen(path, "rb");
	if (!file)
		fail("cannot open", path);
	return file;
}

/* Reads the next line that is neither empty nor a comment. */
static int next_line(FILE *file, char *line)
{
	while (fgets(line, MAX_LINE, file))
	{
		size_t length = strcspn(line, "\r\n");
		if (!line[length] && length == MAX_LINE - 1)
			fail("line too long", "the limit is 65535 bytes");
		line[length] = 0;
		if (length && line[0] != '#')
			return 1;
	}
	return 0;
}

static void answer_all(fz_context *ctx, const char *path)
{
	static char line[MAX_LINE];
	char *words[MAX_WORDS];
	FILE *file = open_script(path);
	while (next_line(file, line))
	{
		printf("%s = ", line);
		answer(ctx, words, split(line, words));
		printf("\n");
	}
	fclose(file);
}

/* Records the shapes of a script. Returns the page size. */
static fz_rect record(fz_context *ctx, FILE *file, fz_device *dev)
{
	static char line[MAX_LINE];
	char *words[MAX_WORDS];
	fz_rect area = fz_empty_rect;
	fz_matrix ctm = fz_identity;
	fz_stroke_state *stroke = fz_new_stroke_state(ctx);
	fz_path *path = fz_new_path(ctx);
	float color[3] = { 0, 0, 0 };
	float alpha = 1;
	float n[6];

	while (next_line(file, line))
	{
		int count = split(line, words);
		const char *word = words[0];
		int ends_path = 0;

		if (!strcmp(word, "page"))
		{
			numbers(words, count, n, 2);
			area = fz_make_rect(0, 0, n[0], n[1]);
		}
		else if (!strcmp(word, "matrix"))
		{
			numbers(words, count, n, 6);
			ctm = fz_make_matrix(n[0], n[1], n[2], n[3], n[4], n[5]);
		}
		else if (!strcmp(word, "color"))
		{
			numbers(words, count, n, 4);
			memcpy(color, n, sizeof color);
			alpha = n[3];
		}
		else if (!strcmp(word, "stroke"))
		{
			/* width, cap, join, miter limit; caps and joins count from 0 as in PDF */
			numbers(words, count, n, 4);
			fz_drop_stroke_state(ctx, stroke);
			stroke = fz_new_stroke_state(ctx);
			stroke->linewidth = n[0];
			stroke->start_cap = stroke->dash_cap = stroke->end_cap = (fz_linecap)n[1];
			stroke->linejoin = (fz_linejoin)n[2];
			stroke->miterlimit = n[3];
		}
		else if (!strcmp(word, "m"))
		{
			numbers(words, count, n, 2);
			fz_moveto(ctx, path, n[0], n[1]);
		}
		else if (!strcmp(word, "l"))
		{
			numbers(words, count, n, 2);
			fz_lineto(ctx, path, n[0], n[1]);
		}
		else if (!strcmp(word, "c"))
		{
			numbers(words, count, n, 6);
			fz_curveto(ctx, path, n[0], n[1], n[2], n[3], n[4], n[5]);
		}
		else if (!strcmp(word, "h"))
			fz_closepath(ctx, path);
		else if (!strcmp(word, "fill") || !strcmp(word, "eofill"))
		{
			fz_fill_path(ctx, dev, path, word[0] == 'e', ctm, fz_device_rgb(ctx), color, alpha, fz_default_color_params);
			ends_path = 1;
		}
		else if (!strcmp(word, "line"))
		{
			fz_stroke_path(ctx, dev, path, stroke, ctm, fz_device_rgb(ctx), color, alpha, fz_default_color_params);
			ends_path = 1;
		}
		else if (!strcmp(word, "clip"))
		{
			fz_clip_path(ctx, dev, path, 0, ctm, fz_infinite_rect);
			ends_path = 1;
		}
		else if (!strcmp(word, "unclip"))
			fz_pop_clip(ctx, dev);
		else if (!strcmp(word, "group") && count == 3)
			fz_begin_group(ctx, dev, area, NULL, 1, 0, fz_lookup_blendmode(words[1]), strtof(words[2], NULL));
		else if (!strcmp(word, "ungroup"))
			fz_end_group(ctx, dev);
		else if (!strcmp(word, "image") && count == 2)
		{
			/* Images fill the unit square, so the matrix places them. */
			fz_image *image = fz_new_image_from_file(ctx, words[1]);
			fz_fill_image(ctx, dev, image, ctm, alpha, fz_default_color_params);
			fz_drop_image(ctx, image);
		}
		else
			fail("unknown shape", word);

		if (ends_path)
		{
			fz_drop_path(ctx, path);
			path = fz_new_path(ctx);
		}
	}
	fz_drop_path(ctx, path);
	fz_drop_stroke_state(ctx, stroke);
	return area;
}

static void draw(fz_context *ctx, const char *path, const char *output)
{
	FILE *file = open_script(path);
	fz_display_list *list = fz_new_display_list(ctx, fz_infinite_rect);
	fz_device *dev = fz_new_list_device(ctx, list);
	fz_rect area = record(ctx, file, dev);
	fz_pixmap *pixmap;

	fz_close_device(ctx, dev);
	fz_drop_device(ctx, dev);
	fclose(file);
	if (fz_is_empty_rect(area))
		fail("no page size", path);

	pixmap = fz_new_pixmap_with_bbox(ctx, fz_device_rgb(ctx), fz_round_rect(area), NULL, 0);
	fz_clear_pixmap_with_value(ctx, pixmap, 255);
	dev = fz_new_draw_device(ctx, fz_identity, pixmap);
	fz_run_display_list(ctx, list, dev, fz_identity, fz_infinite_rect, NULL);
	fz_close_device(ctx, dev);
	fz_drop_device(ctx, dev);
	fz_save_pixmap_as_pam(ctx, pixmap, output);
	fz_drop_pixmap(ctx, pixmap);
	fz_drop_display_list(ctx, list);
}

int main(int argc, char **argv)
{
	int is_drawing = argc == 4 && !strcmp(argv[1], "draw");
	int failed = 0;
	fz_context *ctx;

	if (!is_drawing && argc != 2)
		fail("usage", "probe FILE, or probe draw FILE OUTPUT");
	ctx = fz_new_context(NULL, NULL, FZ_STORE_DEFAULT);
	if (!ctx)
		fail("cannot start", "MuPDF gave no context");
	fz_var(failed);
	fz_try(ctx)
	{
		if (is_drawing)
			draw(ctx, argv[2], argv[3]);
		else
			answer_all(ctx, argv[1]);
	}
	fz_catch(ctx)
	{
		fz_report_error(ctx);
		failed = 1;
	}
	fz_drop_context(ctx);
	return failed;
}
