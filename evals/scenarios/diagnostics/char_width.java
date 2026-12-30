class Main {
    char plain = /*@plain*/'ab';
    char afterEscape = /*@extra*/'\nx';
    char octal = /*@octal*/'\400';
    char legal = '\377';
    char slash = '\\';
}
//? diag illegal-literal plain
//? diag illegal-literal extra
//? diag illegal-literal octal
//? diag only illegal-literal
