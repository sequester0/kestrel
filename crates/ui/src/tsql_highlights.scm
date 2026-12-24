; Highlights for tree-sitter-tsql.
;
; Every capture maps to a syntax key in gpui-component's theme palette.
; Keywords the grammar tokenizes are matched as anonymous nodes; the permissive
; statement token streams leave many T-SQL keywords, types and built-ins as
; identifiers, so those are classified by case-insensitive text predicates.

(comment) @comment
(string) @string
(number) @number
(operator) @operator
(variable) @variable
(sqlcmd_variable) @variable
(bracketed_identifier) @property
(quoted_identifier) @property
(dotted_name) @property
(temp_name) @property

[
  "("
  ")"
] @punctuation.bracket

[
  ","
  "."
  ";"
] @punctuation.delimiter

[
  "="
  "*"
] @operator

[
  "AFTER"
  "ALL"
  "ALTER"
  "AS"
  "ATOMIC"
  "BACKUP"
  "BEGIN"
  "BREAK"
  "BULK"
  "CASE"
  "CATCH"
  "CHECKPOINT"
  "CLOSE"
  "COMMIT"
  "CONVERSATION"
  "CONTINUE"
  "CREATE"
  "DATABASE"
  "DBCC"
  "DEALLOCATE"
  "DECLARE"
  "DEFAULT"
  "DELETE"
  "DENY"
  "DIALOG"
  "DISABLE"
  "DISTRIBUTED"
  "DROP"
  "ELSE"
  "ENABLE"
  "END"
  "EXCEPT"
  "EXEC"
  "EXECUTE"
  "EXISTS"
  "EXTERNAL"
  "FETCH"
  "FOR"
  "FROM"
  "FUNCTION"
  "GO"
  "GOTO"
  "GRANT"
  "IF"
  "INSERT"
  "INSTEAD"
  "INTERSECT"
  "INTO"
  "KILL"
  "MERGE"
  "NAME"
  "OF"
  "ON"
  "OPEN"
  "OR"
  "PERCENT"
  "PRINT"
  "PROC"
  "PROCEDURE"
  "RAISERROR"
  "READTEXT"
  "RECONFIGURE"
  "RESTORE"
  "RETURN"
  "RETURNS"
  "REVERT"
  "REVOKE"
  "ROLLBACK"
  "SAVE"
  "SELECT"
  "SERVER"
  "SET"
  "SETUSER"
  "SHUTDOWN"
  "TABLE"
  "THEN"
  "THROW"
  "TOP"
  "TRAN"
  "TRANSACTION"
  "TRIGGER"
  "TRUNCATE"
  "TRY"
  "UNION"
  "UPDATE"
  "UPDATETEXT"
  "USE"
  "VALUES"
  "VIEW"
  "WAITFOR"
  "WHEN"
  "WHILE"
  "WITH"
  "WRITETEXT"
] @keyword

((identifier) @keyword
  (#match? @keyword "(?i)^(and|ansi_nulls|ansi_padding|ansi_warnings|apply|arithabort|asc|between|by|concat_null_yields_null|cross|current|desc|distinct|following|forcescan|forceseek|full|group|having|holdlock|identity_insert|implicit_transactions|in|inner|is|join|left|like|matched|next|nocount|nolock|not|nowait|offset|only|order|outer|output|over|partition|preceding|quoted_identifier|range|readcommitted|readpast|readuncommitted|repeatableread|right|row|rowcount|rowlock|rows|serializable|snapshot|some|source|statistics|tablock|tablockx|target|ties|unbounded|updlock|where|xact_abort)$"))

((identifier) @type
  (#match? @type "(?i)^(bigint|binary|bit|char|date|datetime|datetime2|datetimeoffset|decimal|float|geography|geometry|hierarchyid|image|int|integer|money|nchar|ntext|numeric|nvarchar|real|rowversion|smalldatetime|smallint|smallmoney|sql_variant|sysname|text|time|timestamp|tinyint|uniqueidentifier|varbinary|varchar|xml)$"))

((identifier) @function
  (#match? @function "(?i)^(abs|acos|asin|atan|atn2|avg|cast|ceiling|charindex|choose|coalesce|concat|concat_ws|convert|cos|cot|count|count_big|current_timestamp|dateadd|datediff|datediff_big|datename|datepart|datefromparts|datetime2fromparts|datetimefromparts|datetimeoffsetfromparts|day|db_id|db_name|degrees|dense_rank|difference|eomonth|error_line|error_message|error_number|error_procedure|error_severity|error_state|exp|first_value|floor|format|getdate|getutcdate|iif|isdate|isnull|isnumeric|json_modify|json_query|json_value|lag|last_value|lead|len|log|log10|lower|ltrim|max|min|month|newid|newsequentialid|ntile|nullif|object_id|object_name|object_schema_name|openjson|parse|patindex|pi|power|quotename|rand|rank|replace|replicate|reverse|round|row_number|rtrim|schema_name|scope_identity|sign|sin|soundex|space|sqrt|square|stdev|stdevp|string_agg|string_escape|string_split|stuff|substring|sum|sysdatetime|sysdatetimeoffset|sysutcdatetime|tan|trim|try_cast|try_convert|try_parse|upper|var|varp|year)$"))

((identifier) @boolean
  (#match? @boolean "(?i)^(true|false)$"))

((identifier) @constant
  (#match? @constant "(?i)^null$"))
