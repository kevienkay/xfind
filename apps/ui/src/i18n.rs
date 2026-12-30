//! Interface strings for the desktop window.
//!
//! # Why a table in the binary and not files on disk
//!
//! A launcher is often the only thing on screen when something is wrong, and
//! "the translations failed to load" is not a state it can afford. The strings
//! are compiled in, one table with every language side by side: adding a key
//! means adding a row, and the macro refuses a row that is not ten strings.
//!
//! # Why one table and not ten match arms
//!
//! Ten files with a `match key` each drift: a key added to one language and
//! forgotten in another still compiles. Here the ten translations for a key sit
//! on the same line, so a missing one is a compile error and a mismatched
//! placeholder is caught by a test that compares `{0}` sets against English.
//!
//! # Why a global rather than passing a `Language` through every function
//!
//! The window renders from a dozen modules and background threads build
//! progress messages; threading a language parameter through all of them would
//! be a change to every signature for a value that is process-wide and changes
//! only when the user picks another language in Settings.

use std::sync::atomic::{AtomicU8, Ordering};

/// The languages the window ships. The order is the column order in the table
/// below and the value stored in the global.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    En,
    Zh,
    ZhTw,
    Ja,
    Ko,
    De,
    Fr,
    Es,
    Pt,
    Ar,
}

impl Language {
    pub const ALL: [Language; 10] = [
        Language::En,
        Language::Zh,
        Language::ZhTw,
        Language::Ja,
        Language::Ko,
        Language::De,
        Language::Fr,
        Language::Es,
        Language::Pt,
        Language::Ar,
    ];

    /// The code written to the config file.
    pub fn code(self) -> &'static str {
        match self {
            Language::En => "en",
            Language::Zh => "zh",
            Language::ZhTw => "zh-TW",
            Language::Ja => "ja",
            Language::Ko => "ko",
            Language::De => "de",
            Language::Fr => "fr",
            Language::Es => "es",
            Language::Pt => "pt",
            Language::Ar => "ar",
        }
    }

    /// The language's own name, shown in the picker. Never translated: a person
    /// looking for their language looks for the word they would write.
    pub fn native_name(self) -> &'static str {
        match self {
            Language::En => "English",
            Language::Zh => "简体中文",
            Language::ZhTw => "繁體中文",
            Language::Ja => "日本語",
            Language::Ko => "한국어",
            Language::De => "Deutsch",
            Language::Fr => "Français",
            Language::Es => "Español",
            Language::Pt => "Português",
            Language::Ar => "العربية",
        }
    }

    /// Whether the language is written right to left. Kept for the layout
    /// work: GPUI has no text-direction property yet, so Arabic text is
    /// translated but still laid out left to right inside its row.
    #[allow(dead_code)]
    pub fn is_rtl(self) -> bool {
        matches!(self, Language::Ar)
    }

    /// Accepts a BCP-47 tag as the OS reports it (`zh-Hans-CN`, `pt-BR`,
    /// `en_US.UTF-8`) and maps it to a language this build has.
    pub fn from_code(code: &str) -> Option<Language> {
        let lowered = code.trim().to_ascii_lowercase().replace('_', "-");
        if lowered.starts_with("zh-hant")
            || lowered.starts_with("zh-tw")
            || lowered.starts_with("zh-hk")
            || lowered.starts_with("zh-mo")
        {
            return Some(Language::ZhTw);
        }
        let primary = lowered.split('-').next().unwrap_or("");
        match primary {
            "en" => Some(Language::En),
            "zh" => Some(Language::Zh),
            "ja" => Some(Language::Ja),
            "ko" => Some(Language::Ko),
            "de" => Some(Language::De),
            "fr" => Some(Language::Fr),
            "es" => Some(Language::Es),
            "pt" => Some(Language::Pt),
            "ar" => Some(Language::Ar),
            _ => None,
        }
    }
}

/// What the OS is set to, as far as it can be read.
///
/// Falls back to English: a language this build does not have is better served
/// by English than by the wrong one of the nine.
pub fn detect() -> Language {
    sys_locale::get_locale()
        .and_then(|locale| Language::from_code(&locale))
        .unwrap_or(Language::En)
}

/// The configured language, or the system's when the setting is absent or
/// `system`.
pub fn resolve(setting: Option<&str>) -> Language {
    match setting {
        Some(value) if value.eq_ignore_ascii_case("system") => detect(),
        Some(value) => Language::from_code(value).unwrap_or_else(detect),
        None => detect(),
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(Language::En as u8);

/// Switch the language for every string produced from here on. Existing
/// messages already stored in view state keep the language they were built in
/// until they are replaced — that is one frame of stale text, not a bug worth
/// re-deriving state for.
pub fn set(language: Language) {
    CURRENT.store(language as u8, Ordering::Relaxed);
}

pub fn current() -> Language {
    Language::ALL
        .get(CURRENT.load(Ordering::Relaxed) as usize)
        .copied()
        .unwrap_or(Language::En)
}

/// The translation of `key` in the current language.
pub fn t(key: Key) -> &'static str {
    text(current(), key)
}

/// A translation with `{0}`, `{1}`… replaced by `args`. Word order is the
/// translator's: a template may put `{1}` before `{0}` where the grammar needs
/// it, which is the whole reason this is not `format!`.
pub fn tf(key: Key, args: &[&str]) -> String {
    format_for(current(), key, args)
}

pub fn format_for(language: Language, key: Key, args: &[&str]) -> String {
    let template = text(language, key);
    let mut out = String::with_capacity(template.len() + 16);
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b'}' {
                let index: usize = template[i + 1..j].parse().unwrap_or(usize::MAX);
                if let Some(arg) = args.get(index) {
                    out.push_str(arg);
                    i = j + 1;
                    continue;
                }
            }
        }
        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

macro_rules! define_strings {
    ($($key:ident => [$en:expr, $zh:expr, $tw:expr, $ja:expr, $ko:expr, $de:expr, $fr:expr, $es:expr, $pt:expr, $ar:expr $(,)?]),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[allow(dead_code)] // some keys are only built on one platform (Wayland, tray)
        pub enum Key {
            $($key),*
        }

        pub fn text(language: Language, key: Key) -> &'static str {
            match key {
                $(Key::$key => [$en, $zh, $tw, $ja, $ko, $de, $fr, $es, $pt, $ar][language as usize]),*
            }
        }

        #[cfg(test)]
        pub const ALL_KEYS: &[Key] = &[$(Key::$key),*];

        #[cfg(test)]
        pub fn english(key: Key) -> &'static str {
            match key {
                $(Key::$key => $en),*
            }
        }
    };
}

define_strings! {
    // ---- search window -------------------------------------------------
    Searches => ["Searches","常用搜索","常用搜尋","検索履歴","검색 목록","Suchen","Recherches","Búsquedas","Pesquisas","عمليات البحث"],
    BookmarkSearch => ["Bookmark search","收藏当前搜索","收藏目前搜尋","検索を保存","검색 저장","Suche speichern","Ajouter aux favoris","Guardar búsqueda","Salvar pesquisa","حفظ البحث"],
    Unbookmark => ["Remove bookmark","取消收藏","取消收藏","お気に入りから削除","북마크 삭제","Lesezeichen entfernen","Retirer des favoris","Quitar favorito","Remover favorito","إزالة الإشارة"],
    ClearRecent => ["Clear recent searches","清除本次搜索历史","清除本次搜尋記錄","履歴を消去","최근 검색 지우기","Verlauf löschen","Effacer l’historique","Borrar historial","Limpar histórico","مسح السجل"],
    BrowseFiles => ["Browse all files","浏览全部文件","瀏覽全部檔案","すべてのファイル","모든 파일","Alle Dateien","Tous les fichiers","Todos los archivos","Todos os arquivos","جميع الملفات"],
    SortName => ["Name","名称","名稱","名前","이름","Name","Nom","Nombre","Nome","الاسم"],
    SortPath => ["Path","路径","路徑","パス","경로","Pfad","Chemin","Ruta","Caminho","المسار"],
    SortSize => ["Size","大小","大小","サイズ","크기","Größe","Taille","Tamaño","Tamanho","الحجم"],
    SortTime => ["Modified","修改时间","修改時間","更新日時","수정일","Geändert","Modifié","Modificado","Modificado","التعديل"],
    SortExt => ["Ext.","扩展名","副檔名","拡張子","확장자","Endung","Ext.","Ext.","Ext.","الامتداد"],
    CopyFilesTo => ["Copy to…","复制到…","複製到…","コピー先…","복사 위치…","Kopieren nach…","Copier vers…","Copiar a…","Copiar para…","نسخ إلى…"],
    RenameFile => ["Rename or move…","重命名或移动…","重新命名或移動…","名前変更・移動…","이름 바꾸기 또는 이동…","Umbenennen oder verschieben…","Renommer ou déplacer…","Renombrar o mover…","Renomear ou mover…","إعادة تسمية أو نقل…"],
    MoveFilesTo => ["Move to…","移动到…","移動到…","移動先…","이동 위치…","Verschieben nach…","Déplacer vers…","Mover a…","Mover para…","نقل إلى…"],
    MoveDone => ["Moved","已移动","已移動","移動済み","이동됨","Verschoben","Déplacé","Movido","Movido","تم النقل"],
    CopyDone => ["Copied","已复制","已複製","コピー済み","복사됨","Kopiert","Copié","Copiado","Copiado","تم النسخ"],
    LoadedRows => ["Select loaded","选中已加载项","選取已載入項目","読込済みを選択","로드된 항목 선택","Geladene auswählen","Sélectionner les éléments chargés","Seleccionar cargados","Selecionar carregados","تحديد العناصر المحمّلة"],
    SearchPlaceholder => [
        "Search files…", "搜索文件…", "搜尋檔案…", "ファイルを検索…", "파일 검색…",
        "Dateien suchen…", "Rechercher des fichiers…", "Buscar archivos…",
        "Pesquisar arquivos…", "البحث في الملفات…",
    ],
    ModeFileNames => [
        "File names", "文件名", "檔案名稱", "ファイル名", "파일 이름",
        "Dateinamen", "Noms de fichiers", "Nombres de archivo",
        "Nomes de arquivos", "أسماء الملفات",
    ],
    ModeFileContents => [
        "File contents", "文件内容", "檔案內容", "ファイルの内容", "파일 내용",
        "Dateiinhalte", "Contenu des fichiers", "Contenido de archivos",
        "Conteúdo dos arquivos", "محتوى الملفات",
    ],
    SettingsButton => [
        "Settings", "设置", "設定", "設定", "설정",
        "Einstellungen", "Paramètres", "Configuración", "Configurações", "الإعدادات",
    ],
    TryAgain => [
        "Try again", "重试", "重試", "再試行", "다시 시도",
        "Erneut versuchen", "Réessayer", "Intentar de nuevo", "Tentar novamente",
        "حاول مرة أخرى",
    ],
    StopIndexing => [
        "Stop indexing", "停止索引", "停止索引", "インデックス作成を停止", "인덱싱 중지",
        "Indizierung stoppen", "Arrêter l’indexation", "Detener la indexación",
        "Interromper a indexação", "إيقاف الفهرسة",
    ],
    Stopping => [
        "Stopping…", "正在停止…", "正在停止…", "停止中…", "중지 중…",
        "Wird gestoppt…", "Arrêt…", "Deteniendo…", "Interrompendo…", "جارٍ الإيقاف…",
    ],
    SearchSavedIndex => [
        "Search saved index", "搜索已保存的索引", "搜尋已儲存的索引", "保存済みインデックスを検索",
        "저장된 인덱스 검색", "Gespeicherten Index durchsuchen", "Rechercher dans l’index enregistré",
        "Buscar en el índice guardado", "Pesquisar no índice salvo", "البحث في الفهرس المحفوظ",
    ],
    ShowInFolder => [
        "Show in folder", "在文件夹中显示", "在資料夾中顯示", "フォルダで表示", "폴더에서 보기",
        "Im Ordner anzeigen", "Afficher dans le dossier", "Mostrar en la carpeta",
        "Mostrar na pasta", "إظهار في المجلد",
    ],
    CopyPath => [
        "Copy path", "复制路径", "複製路徑", "パスをコピー", "경로 복사",
        "Pfad kopieren", "Copier le chemin", "Copiar ruta", "Copiar caminho", "نسخ المسار",
    ],
    ContentMatchUnavailable => [
        "Content match · preview unavailable", "内容匹配 · 预览不可用", "內容相符 · 無法預覽",
        "内容が一致 · プレビューできません", "내용 일치 · 미리 보기 불가",
        "Inhaltsfund · Vorschau nicht verfügbar",
        "Correspondance dans le contenu · aperçu indisponible",
        "Coincidencia de contenido · vista previa no disponible",
        "Correspondência de conteúdo · prévia indisponível",
        "تطابق المحتوى · المعاينة غير متاحة",
    ],
    Folder => [
        "Folder", "文件夹", "資料夾", "フォルダ", "폴더",
        "Ordner", "Dossier", "Carpeta", "Pasta", "مجلد",
    ],
    Offline => [
        "Offline", "离线", "離線", "オフライン", "오프라인",
        "Offline", "Hors ligne", "Sin conexión", "Offline", "غير متصل",
    ],
    UpdatingResults => [
        "Updating results…", "正在更新结果…", "正在更新結果…", "結果を更新中…",
        "결과 업데이트 중…", "Ergebnisse werden aktualisiert…",
        "Mise à jour des résultats…", "Actualizando resultados…",
        "Atualizando resultados…", "جارٍ تحديث النتائج…",
    ],
    Searching => [
        "Searching…", "搜索中…", "搜尋中…", "検索中…", "검색 중…",
        "Suche läuft…", "Recherche…", "Buscando…", "Pesquisando…", "جارٍ البحث…",
    ],
    MsToDraw => [
        "{0} ms to draw", "{0} 毫秒绘制", "{0} 毫秒繪製", "描画 {0} ミリ秒", "그리기 {0}ms",
        "{0} ms bis zum Zeichnen", "{0} ms pour l’affichage", "{0} ms hasta dibujar",
        "{0} ms para desenhar", "{0} مللي ثانية للرسم",
    ],
    MsEngine => [
        "{0} ms engine", "引擎 {0} 毫秒", "引擎 {0} 毫秒", "エンジン {0} ミリ秒", "엔진 {0}ms",
        "{0} ms Engine", "moteur {0} ms", "motor {0} ms", "mecanismo {0} ms",
        "المحرك {0} مللي ثانية",
    ],
    ShortcutHints => [
        "↑↓ · ↵ Open · Esc", "↑↓ · ↵ 打开 · Esc", "↑↓ · ↵ 開啟 · Esc", "↑↓ · ↵ 開く · Esc",
        "↑↓ · ↵ 열기 · Esc", "↑↓ · ↵ Öffnen · Esc", "↑↓ · ↵ Ouvrir · Esc",
        "↑↓ · ↵ Abrir · Esc", "↑↓ · ↵ Abrir · Esc", "↑↓ · ↵ فتح · Esc",
    ],
    StatusUnranked => [
        "{0} of {1} matches · unranked", "匹配 {1} 项中的 {0} 项 · 未排序",
        "符合 {1} 項中的 {0} 項 · 未排序", "{1} 件中 {0} 件が一致 · 未ランク",
        "{1}개 중 {0}개 일치 · 순위 없음", "{0} von {1} Treffern · ohne Rangfolge",
        "{0} sur {1} correspondances · sans classement",
        "{0} de {1} coincidencias · sin clasificar",
        "{0} de {1} correspondências · sem classificação",
        "{0} من {1} تطابق · بدون ترتيب",
    ],
    StatusShown => [
        "{0}{1} shown · {2} indexed", "已显示 {0}{1} · 已索引 {2}", "已顯示 {0}{1} · 已索引 {2}",
        "{0}{1} 件を表示 · {2} 件を索引済み", "{0}{1}개 표시 · {2}개 인덱싱됨",
        "{0}{1} angezeigt · {2} indiziert", "{0}{1} affichés · {2} indexés",
        "{0}{1} mostrados · {2} indexados", "{0}{1} exibidos · {2} indexados",
        "عرض {0}{1} · فهرسة {2}",
    ],
    ModeFilename => [
        "filename", "文件名", "檔名", "ファイル名", "파일명",
        "Dateiname", "nom de fichier", "nombre de archivo", "nome de arquivo", "اسم الملف",
    ],
    ModeContent => [
        "content", "内容", "內容", "内容", "내용",
        "Inhalt", "contenu", "contenido", "conteúdo", "المحتوى",
    ],
    ModeCombined => [
        "combined", "组合", "組合", "複合", "복합",
        "kombiniert", "combiné", "combinado", "combinado", "مدمج",
    ],
    EmptyPreparingTitle => [
        "Preparing your index", "正在准备索引", "正在準備索引", "インデックスを準備しています",
        "인덱스 준비 중", "Index wird vorbereitet", "Préparation de l’index",
        "Preparando el índice", "Preparando o índice", "جارٍ تجهيز الفهرس",
    ],
    EmptyPreparingDetail => [
        "Loading your saved index. File changes will be checked in the background.",
        "正在加载已有索引，文件变化将在后台更新。", "正在載入已有索引，檔案變更將在背景更新。",
        "保存済みのインデックスを読み込んでいます。ファイルの変更はバックグラウンドで確認します。",
        "저장된 색인을 불러오는 중입니다. 파일 변경 사항은 백그라운드에서 확인합니다.",
        "Der gespeicherte Index wird geladen. Dateiänderungen werden im Hintergrund geprüft.",
        "Chargement de l’index enregistré. Les modifications des fichiers seront vérifiées en arrière-plan.",
        "Cargando el índice guardado. Los cambios en los archivos se comprobarán en segundo plano.",
        "Carregando o índice salvo. As alterações nos arquivos serão verificadas em segundo plano.",
        "جارٍ تحميل الفهرس المحفوظ. سيتم التحقق من تغييرات الملفات في الخلفية.",
    ],
    EmptySearchingDetail => [
        "Your latest query is being processed.", "正在处理你最新的查询。", "正在處理你最新的查詢。",
        "最新のクエリを処理しています。", "최신 검색어를 처리하고 있습니다.",
        "Ihre letzte Abfrage wird verarbeitet.", "Votre dernière requête est en cours de traitement.",
        "Se está procesando tu última consulta.", "Sua consulta mais recente está sendo processada.",
        "جارٍ معالجة آخر استعلام لك.",
    ],
    EmptyNeedsContentTitle => [
        "Search inside your files", "搜索文件里的内容", "搜尋檔案裡的內容", "ファイルの中を検索",
        "파일 내용 검색", "In Dateien suchen", "Rechercher dans vos fichiers",
        "Buscar dentro de tus archivos", "Pesquisar dentro dos arquivos", "البحث داخل ملفاتك",
    ],
    EmptyNeedsContentDetail => [
        "Build a file contents index to search text inside documents and code.",
        "建立文件内容索引，即可搜索文档和代码中的文字。",
        "建立檔案內容索引，即可搜尋文件與程式碼中的文字。",
        "ファイル内容のインデックスを作成すると、ドキュメントやコード内のテキストを検索できます。",
        "파일 내용 인덱스를 만들면 문서와 코드의 텍스트를 검색할 수 있습니다.",
        "Erstellen Sie einen Dateiinhaltsindex, um Text in Dokumenten und Code zu durchsuchen.",
        "Créez un index du contenu des fichiers pour rechercher du texte dans les documents et le code.",
        "Crea un índice de contenido de archivos para buscar texto en documentos y código.",
        "Crie um índice de conteúdo de arquivos para pesquisar texto em documentos e código.",
        "أنشئ فهرسًا لمحتوى الملفات للبحث عن النص داخل المستندات والتعليمات البرمجية.",
    ],
    EmptyNeedsAttentionTitle => [
        "Search needs attention", "搜索需要处理", "搜尋需要處理", "検索に注意が必要です",
        "검색에 확인이 필요합니다", "Die Suche erfordert Aufmerksamkeit",
        "La recherche nécessite votre attention", "La búsqueda requiere atención",
        "A pesquisa precisa de atenção", "يحتاج البحث إلى انتباه",
    ],
    EmptyWelcomeTitle => [
        "Find a file. Keep your flow.", "找到文件，不打断思路。", "找到檔案，不打斷思緒。",
        "ファイルを見つけて、作業を続ける。", "파일을 찾고 흐름을 이어가세요.",
        "Datei finden. Im Fluss bleiben.", "Trouvez un fichier. Restez concentré.",
        "Encuentra un archivo. Sigue tu ritmo.", "Encontre um arquivo. Mantenha o ritmo.",
        "اعثر على الملف وتابع عملك.",
    ],
    EmptyWelcomeDetail => [
        "Search by name, or switch to file contents. Try ext:pdf or path:Documents.",
        "按名称搜索，或切换到文件内容。试试 ext:pdf 或 path:Documents。",
        "依名稱搜尋，或切換到檔案內容。試試 ext:pdf 或 path:Documents。",
        "名前で検索するか、ファイルの内容に切り替えます。ext:pdf や path:Documents を試してください。",
        "이름으로 검색하거나 파일 내용으로 전환하세요. ext:pdf 또는 path:Documents를 입력해 보세요.",
        "Nach Namen suchen oder zu Dateiinhalten wechseln. Probieren Sie ext:pdf oder path:Documents.",
        "Recherchez par nom ou passez au contenu des fichiers. Essayez ext:pdf ou path:Documents.",
        "Busca por nombre o cambia al contenido de archivos. Prueba ext:pdf o path:Documents.",
        "Pesquise por nome ou mude para o conteúdo dos arquivos. Experimente ext:pdf ou path:Documents.",
        "ابحث بالاسم أو انتقل إلى محتوى الملفات. جرّب ext:pdf أو path:Documents.",
    ],
    EmptyNoMatchesTitle => [
        "No matching files", "没有匹配的文件", "沒有符合的檔案", "一致するファイルがありません",
        "일치하는 파일이 없습니다", "Keine passenden Dateien", "Aucun fichier correspondant",
        "No hay archivos coincidentes", "Nenhum arquivo correspondente", "لا توجد ملفات مطابقة",
    ],
    EmptyNoMatchesDetail => [
        "Try a shorter name, another search mode, or check your indexed folders in Settings.",
        "试试更短的名称、其他搜索模式，或到设置里检查已索引的文件夹。",
        "試試更短的名稱、其他搜尋模式，或到設定裡檢查已索引的資料夾。",
        "短い名前や別の検索モードを試すか、設定で索引済みフォルダを確認してください。",
        "더 짧은 이름이나 다른 검색 모드를 시도하거나 설정에서 인덱싱된 폴더를 확인하세요.",
        "Versuchen Sie einen kürzeren Namen, einen anderen Suchmodus oder prüfen Sie Ihre indizierten Ordner in den Einstellungen.",
        "Essayez un nom plus court, un autre mode de recherche, ou vérifiez vos dossiers indexés dans les Paramètres.",
        "Prueba un nombre más corto, otro modo de búsqueda o revisa tus carpetas indexadas en Configuración.",
        "Tente um nome mais curto, outro modo de pesquisa ou verifique suas pastas indexadas em Configurações.",
        "جرّب اسمًا أقصر أو وضع بحث آخر أو تحقق من المجلدات المفهرسة في الإعدادات.",
    ],
    SetupFileContents => [
        "Choose folders to index…", "选择要索引的目录…", "選擇要索引的資料夾…", "索引を作成するフォルダを選択…",
        "인덱싱할 폴더 선택…", "Ordner zum Indizieren auswählen…", "Choisir les dossiers à indexer…",
        "Elegir las carpetas que se indexarán…", "Escolher pastas para indexar…",
        "اختر المجلدات المراد فهرستها…",
    ],
    EmptyStarting => [
        "Starting the index — this takes a few seconds on a full disk.",
        "正在启动索引 —— 整块磁盘需要几秒钟。", "正在啟動索引 —— 整顆磁碟需要幾秒鐘。",
        "インデックスを起動しています。ディスク全体では数秒かかります。",
        "인덱스를 시작하는 중입니다. 전체 디스크는 몇 초 걸립니다.",
        "Index wird gestartet – auf einer vollen Festplatte dauert das einige Sekunden.",
        "Démarrage de l’index — cela prend quelques secondes sur un disque complet.",
        "Iniciando el índice: tarda unos segundos en un disco completo.",
        "Iniciando o índice — leva alguns segundos em um disco completo.",
        "جارٍ بدء الفهرس — يستغرق ذلك بضع ثوانٍ على قرص كامل.",
    ],
    EmptyTypeToSearch => [
        "Type to search.", "输入以搜索。", "輸入以搜尋。", "入力して検索。", "입력하여 검색하세요.",
        "Tippen zum Suchen.", "Tapez pour rechercher.", "Escribe para buscar.",
        "Digite para pesquisar.", "اكتب للبحث.",
    ],
    EmptyNoMatches => [
        "No matches.", "没有匹配项。", "沒有符合項目。", "一致する項目がありません。",
        "일치하는 항목이 없습니다.", "Keine Treffer.", "Aucune correspondance.",
        "Sin coincidencias.", "Nenhuma correspondência.", "لا توجد نتائج مطابقة.",
    ],

    // ---- notices and errors -------------------------------------------
    NoHomeDirectory => [
        "no home directory", "没有主目录", "沒有主目錄", "ホームディレクトリがありません",
        "홈 디렉터리가 없습니다", "Kein Home-Verzeichnis", "Pas de dossier personnel",
        "No hay directorio personal", "Sem diretório pessoal", "لا يوجد دليل منزلي",
    ],
    MissingCliBinary => [
        "cannot find the `fastfind` binary next to this app",
        "在这个应用旁边找不到 `fastfind` 可执行文件",
        "在這個應用程式旁邊找不到 `fastfind` 執行檔",
        "このアプリの隣に `fastfind` バイナリが見つかりません",
        "이 앱 옆에서 `fastfind` 실행 파일을 찾을 수 없습니다",
        "Die `fastfind`-Binary neben dieser App wurde nicht gefunden",
        "Impossible de trouver le binaire `fastfind` à côté de cette application",
        "No se encuentra el binario `fastfind` junto a esta aplicación",
        "Não foi possível encontrar o binário `fastfind` ao lado deste aplicativo",
        "تعذر العثور على الملف التنفيذي `fastfind` بجوار هذا التطبيق",
    ],
    ConnectFailed => [
        "Could not connect to the index. Try again.", "无法连接到索引。请重试。",
        "無法連接到索引。請重試。", "インデックスに接続できませんでした。再試行してください。",
        "인덱스에 연결할 수 없습니다. 다시 시도하세요.",
        "Verbindung zum Index fehlgeschlagen. Erneut versuchen.",
        "Impossible de se connecter à l’index. Réessayez.",
        "No se pudo conectar al índice. Inténtalo de nuevo.",
        "Não foi possível conectar ao índice. Tente novamente.",
        "تعذر الاتصال بالفهرس. حاول مرة أخرى.",
    ],
    NoIndexAvailable => [
        "No index is available. Open Settings to build one.",
        "没有可用的索引。打开设置来建立一个。", "沒有可用的索引。開啟設定來建立一個。",
        "利用できるインデックスがありません。設定を開いて作成してください。",
        "사용할 수 있는 인덱스가 없습니다. 설정을 열어 만드세요.",
        "Kein Index verfügbar. Öffnen Sie die Einstellungen, um einen zu erstellen.",
        "Aucun index disponible. Ouvrez les Paramètres pour en créer un.",
        "No hay ningún índice disponible. Abre Configuración para crear uno.",
        "Nenhum índice disponível. Abra Configurações para criar um.",
        "لا يتوفر أي فهرس. افتح الإعدادات لإنشاء واحد.",
    ],
    ContentNotIndexed => [
        "File contents have not been indexed. Open Settings and choose Index file contents.",
        "文件内容尚未索引。打开设置并选择“索引文件内容”。",
        "檔案內容尚未索引。開啟設定並選擇「索引檔案內容」。",
        "ファイルの内容はまだ索引されていません。設定を開き、「ファイル内容を索引」を選択してください。",
        "파일 내용이 아직 인덱싱되지 않았습니다. 설정을 열고 '파일 내용 인덱싱'을 선택하세요.",
        "Dateiinhalte wurden nicht indiziert. Öffnen Sie die Einstellungen und wählen Sie „Dateiinhalte indizieren“.",
        "Le contenu des fichiers n’a pas été indexé. Ouvrez les Paramètres et choisissez Indexer le contenu des fichiers.",
        "No se ha indexado el contenido de los archivos. Abre Configuración y elige Indexar contenido de archivos.",
        "O conteúdo dos arquivos não foi indexado. Abra Configurações e escolha Indexar conteúdo dos arquivos.",
        "لم تتم فهرسة محتوى الملفات. افتح الإعدادات واختر فهرسة محتوى الملفات.",
    ],
    SearchFailed => [
        "The search could not be completed.", "搜索未能完成。", "搜尋未能完成。",
        "検索を完了できませんでした。", "검색을 완료할 수 없습니다.",
        "Die Suche konnte nicht abgeschlossen werden.", "La recherche n’a pas pu aboutir.",
        "No se pudo completar la búsqueda.", "Não foi possível concluir a pesquisa.",
        "تعذر إكمال البحث.",
    ],
    ServiceDisconnected => [
        "The index service disconnected. Try connecting again.",
        "索引服务已断开连接。请重新连接。", "索引服務已中斷連線。請重新連線。",
        "インデックスサービスとの接続が切れました。再接続してください。",
        "인덱스 서비스 연결이 끊어졌습니다. 다시 연결해 보세요.",
        "Der Indexdienst wurde getrennt. Versuchen Sie erneut, sich zu verbinden.",
        "Le service d’index s’est déconnecté. Essayez de vous reconnecter.",
        "El servicio de índice se desconectó. Intenta conectarte de nuevo.",
        "O serviço de índice desconectou. Tente conectar novamente.",
        "انقطع الاتصال بخدمة الفهرس. حاول الاتصال مرة أخرى.",
    ],
    ConfigUnknownSetting => [
        "config: unknown setting {0} (known: {1})",
        "配置：未知设置项 {0}（已知：{1}）", "設定：未知設定項 {0}（已知：{1}）",
        "設定: 不明な項目 {0}（有効: {1}）", "설정: 알 수 없는 항목 {0}(알려진 항목: {1})",
        "Konfiguration: unbekannte Einstellung {0} (bekannt: {1})",
        "configuration : paramètre inconnu {0} (connus : {1})",
        "configuración: ajuste desconocido {0} (conocidos: {1})",
        "configuração: opção desconhecida {0} (conhecidas: {1})",
        "الإعدادات: إعداد غير معروف {0} (المعروف: {1})",
    ],
    OpenFileFailed => [
        "Could not open the file: {0}", "无法打开文件：{0}", "無法開啟檔案：{0}",
        "ファイルを開けませんでした: {0}", "파일을 열 수 없습니다: {0}",
        "Datei konnte nicht geöffnet werden: {0}", "Impossible d’ouvrir le fichier : {0}",
        "No se pudo abrir el archivo: {0}", "Não foi possível abrir o arquivo: {0}",
        "تعذر فتح الملف: {0}",
    ],
    OpenFileDefaultFailed => [
        "Could not open the file with its default application.",
        "无法用默认应用打开该文件。", "無法用預設應用程式開啟該檔案。",
        "既定のアプリでファイルを開けませんでした。", "기본 앱으로 파일을 열 수 없습니다.",
        "Die Datei konnte nicht mit der Standardanwendung geöffnet werden.",
        "Impossible d’ouvrir le fichier avec l’application par défaut.",
        "No se pudo abrir el archivo con su aplicación predeterminada.",
        "Não foi possível abrir o arquivo com o aplicativo padrão.",
        "تعذر فتح الملف بالتطبيق الافتراضي.",
    ],
    CannotOpenIndexFolder => [
        "Cannot open the index folder: {0}", "无法打开索引文件夹：{0}", "無法開啟索引資料夾：{0}",
        "インデックスフォルダを開けません: {0}", "인덱스 폴더를 열 수 없습니다: {0}",
        "Der Indexordner konnte nicht geöffnet werden: {0}",
        "Impossible d’ouvrir le dossier de l’index : {0}",
        "No se pudo abrir la carpeta del índice: {0}", "Não foi possível abrir a pasta do índice: {0}",
        "تعذر فتح مجلد الفهرس: {0}",
    ],
    CannotWriteServiceLog => [
        "Cannot write the index service log: {0}", "无法写入索引服务日志：{0}",
        "無法寫入索引服務日誌：{0}", "インデックスサービスのログを書き込めません: {0}",
        "인덱스 서비스 로그를 쓸 수 없습니다: {0}",
        "Das Protokoll des Indexdienstes konnte nicht geschrieben werden: {0}",
        "Impossible d’écrire le journal du service d’index : {0}",
        "No se pudo escribir el registro del servicio de índice: {0}",
        "Não foi possível gravar o log do serviço de índice: {0}",
        "تعذر كتابة سجل خدمة الفهرس: {0}",
    ],
    CannotStartService => [
        "Cannot start the index service: {0}", "无法启动索引服务：{0}", "無法啟動索引服務：{0}",
        "インデックスサービスを起動できません: {0}", "인덱스 서비스를 시작할 수 없습니다: {0}",
        "Der Indexdienst konnte nicht gestartet werden: {0}",
        "Impossible de démarrer le service d’index : {0}", "No se pudo iniciar el servicio de índice: {0}",
        "Não foi possível iniciar o serviço de índice: {0}", "تعذر بدء خدمة الفهرس: {0}",
    ],
    ServiceCouldNotStart => [
        "The index service could not start. Try again or rebuild the index in Settings.",
        "索引服务无法启动。请重试，或在设置中重建索引。",
        "索引服務無法啟動。請重試，或在設定中重建索引。",
        "インデックスサービスを起動できませんでした。再試行するか、設定でインデックスを再構築してください。",
        "인덱스 서비스를 시작할 수 없습니다. 다시 시도하거나 설정에서 인덱스를 다시 빌드하세요.",
        "Der Indexdienst konnte nicht gestartet werden. Versuchen Sie es erneut oder bauen Sie den Index in den Einstellungen neu auf.",
        "Le service d’index n’a pas pu démarrer. Réessayez ou reconstruisez l’index dans les Paramètres.",
        "El servicio de índice no pudo iniciarse. Inténtalo de nuevo o reconstruye el índice en Configuración.",
        "O serviço de índice não pôde iniciar. Tente novamente ou reconstrua o índice em Configurações.",
        "تعذر بدء خدمة الفهرس. حاول مرة أخرى أو أعد بناء الفهرس في الإعدادات.",
    ],
    IndexCouldNotOpen => [
        "The index could not be opened. Try again or rebuild it in Settings.",
        "无法打开索引。请重试，或在设置中重建。", "無法開啟索引。請重試，或在設定中重建。",
        "インデックスを開けませんでした。再試行するか、設定で再構築してください。",
        "인덱스를 열 수 없습니다. 다시 시도하거나 설정에서 다시 빌드하세요.",
        "Der Index konnte nicht geöffnet werden. Versuchen Sie es erneut oder bauen Sie ihn in den Einstellungen neu auf.",
        "L’index n’a pas pu être ouvert. Réessayez ou reconstruisez-le dans les Paramètres.",
        "No se pudo abrir el índice. Inténtalo de nuevo o reconstrúyelo en Configuración.",
        "Não foi possível abrir o índice. Tente novamente ou reconstrua-o em Configurações.",
        "تعذر فتح الفهرس. حاول مرة أخرى أو أعد بناءه في الإعدادات.",
    ],
    IndexingComponentMissing => [
        "The indexing component is missing. Reinstall WingFind.",
        "缺少索引组件。请重新安装飞寻 WingFind。", "缺少索引元件。請重新安裝飛尋 WingFind。",
        "インデックスコンポーネントが見つかりません。WingFind を再インストールしてください。",
        "인덱싱 구성 요소가 없습니다. WingFind를 다시 설치하세요.",
        "Die Indizierungskomponente fehlt. Installieren Sie WingFind neu.",
        "Le composant d’indexation est manquant. Réinstallez WingFind.",
        "Falta el componente de indexación. Vuelve a instalar WingFind.",
        "O componente de indexação está ausente. Reinstale o WingFind.",
        "مكوّن الفهرسة مفقود. أعد تثبيت WingFind.",
    ],

    // ---- row context menu ---------------------------------------------
    ViewChanges => [
        "View changes", "查看变化", "查看變更", "変更を表示", "변경 사항 보기",
        "Änderungen", "Voir les changements", "Ver cambios", "Ver alterações", "عرض التغييرات",
    ],
    ReviewPage => [
        "Confirm this page", "确认当前页", "確認本頁", "このページを確認", "현재 페이지 확인",
        "Seite bestätigen", "Confirmer cette page", "Confirmar página", "Confirmar página", "تأكيد هذه الصفحة",
    ],
    ReviewNext => [
        "Confirm and continue", "确认当前页并继续", "確認本頁並繼續", "確認して次へ", "확인 후 계속",
        "Bestätigen und weiter", "Confirmer et continuer", "Confirmar y continuar", "Confirmar e continuar", "تأكيد ومتابعة",
    ],
    ReloadChanges => [
        "Reload", "重新加载", "重新載入", "再読み込み", "새로고침",
        "Neu laden", "Actualiser", "Recargar", "Recarregar", "إعادة التحميل",
    ],
    HideChanges => [
        "Close", "收起", "收合", "閉じる", "닫기",
        "Schließen", "Fermer", "Cerrar", "Fechar", "إغلاق",
    ],
    NoChanges => [
        "No new or updated documents", "没有新增或更新的文档", "沒有新增或更新的文件", "新規または更新された文書はありません", "새 문서나 업데이트된 문서가 없습니다",
        "Keine neuen oder geänderten Dokumente", "Aucun document nouveau ou modifié", "No hay documentos nuevos o actualizados", "Nenhum documento novo ou atualizado", "لا توجد مستندات جديدة أو محدثة",
    ],
    LoadingChanges => [
        "Loading changes…", "正在加载变化…", "正在載入變更…", "変更を読み込み中…", "변경 사항 불러오는 중…",
        "Änderungen werden geladen…", "Chargement des changements…", "Cargando cambios…", "Carregando alterações…", "جارٍ تحميل التغييرات…",
    ],
    ReviewFailed => [
        "Could not confirm this page. Reload changes.", "无法确认当前页，请重新加载变化。", "無法確認本頁，請重新載入變更。", "このページを確認できません。再読み込みしてください。", "현재 페이지를 확인할 수 없습니다. 새로고침하세요.",
        "Bestätigung fehlgeschlagen. Bitte neu laden.", "Confirmation impossible. Actualisez la liste.", "No se pudo confirmar. Recarga la lista.", "Não foi possível confirmar. Recarregue a lista.", "تعذر تأكيد الصفحة. أعد تحميل التغييرات.",
    ],
    ChangesFailed => [
        "Could not load changes. Try reloading.", "无法加载变化，请重试。", "無法載入變更，請重試。", "変更を読み込めません。再試行してください。", "변경 사항을 불러올 수 없습니다. 다시 시도하세요.",
        "Laden fehlgeschlagen. Bitte erneut versuchen.", "Chargement impossible. Réessayez.", "Error de carga. Reinténtalo.", "Falha ao carregar. Tente novamente.", "تعذر التحميل. حاول مرة أخرى.",
    ],
    PreviewFile => ["Preview","预览","預覽","プレビュー","미리 보기","Vorschau","Aperçu","Vista previa","Visualizar","معاينة"],
    NoFilePreview => ["No text preview available","无可用文本预览","無可用文字預覽","テキストプレビューなし","텍스트 미리 보기 없음","Keine Textvorschau verfügbar","Aucun aperçu texte disponible","Sin vista previa de texto","Sem prévia de texto","لا تتوفر معاينة نصية"],
    PreviewMissing => [
        "Preview unavailable. Reload changes.", "无法预览，请重新加载变化。", "無法預覽，請重新載入變更。", "プレビューできません。再読み込みしてください。", "미리 볼 수 없습니다. 새로고침하세요.",
        "Vorschau nicht verfügbar. Bitte neu laden.", "Aperçu indisponible. Actualisez la liste.", "Vista previa no disponible. Recarga la lista.", "Prévia indisponível. Recarregue a lista.", "المعاينة غير متاحة. أعد التحميل.",
    ],
    PreviewLoading => [
        "Loading preview…", "正在加载预览…", "正在載入預覽…", "プレビューを読み込み中…", "미리 보기 로드 중…",
        "Vorschau wird geladen…", "Chargement de l’aperçu…", "Cargando vista previa…", "Carregando prévia…", "جارٍ تحميل المعاينة…",
    ],
    DocPage => [
        "Page", "页码", "頁碼", "ページ", "페이지",
        "Seite", "Page", "Página", "Página", "صفحة",
    ],
    DocParagraph => [
        "Paragraph", "段落", "段落", "段落", "단락",
        "Absatz", "Paragraphe", "Párrafo", "Parágrafo", "فقرة",
    ],
    SaveSearch => [
        "Save search", "保存搜索", "儲存搜尋", "検索を保存", "검색 저장",
        "Suche speichern", "Enregistrer la recherche", "Guardar búsqueda", "Salvar pesquisa", "حفظ البحث",
    ],
    DocRefresh => [
        "Refresh", "刷新", "重新整理", "更新", "새로고침",
        "Aktualisieren", "Actualiser", "Actualizar", "Atualizar", "تحديث",
    ],
    DocHeading => [
        "PDF and Word contents", "PDF 和 Word 正文", "PDF 和 Word 內文", "PDF と Word の本文", "PDF 및 Word 본문",
        "PDF- und Word-Inhalte", "Contenu PDF et Word", "Contenido de PDF y Word", "Conteúdo de PDF e Word", "محتوى PDF وWord",
    ],
    DocHint => [
        "Choose folders to include in Contents search.", "选择要纳入「搜索内容」的目录。", "選擇要納入內容搜尋的資料夾。", "本文検索の対象フォルダを選択します。", "본문을 검색할 폴더를 선택하세요.",
        "Ordner für die Inhaltssuche auswählen.", "Sélectionnez les dossiers à inclure dans la recherche.", "Elige las carpetas para buscar contenido.", "Escolha as pastas para a busca de conteúdo.", "اختر المجلدات للبحث في محتواها.",
    ],
    DocClear => [
        "Clear cache and pause", "清除索引并暂停", "清除索引並暫停", "キャッシュを消去して停止", "캐시 지우고 일시 중지",
        "Cache leeren und pausieren", "Vider le cache et suspendre", "Vaciar caché y pausar", "Limpar cache e pausar", "مسح ذاكرة التخزين المؤقت والإيقاف مؤقتًا",
    ],
    DocLocal => [
        "Indexed text is stored on this device.", "提取的正文仅存储在本机。", "擷取的內文僅儲存在本機。", "本文はこの端末のみに保存されます。", "본문은 이 기기에만 저장됩니다.",
        "Der Text wird nur lokal gespeichert.", "Le texte est conservé sur cet appareil.", "El texto se almacena en este dispositivo.", "O texto é armazenado neste dispositivo.", "يُحفظ النص على هذا الجهاز فقط.",
    ],
    DocUpdating => [
        "Updating document index…", "正在更新文档索引…", "正在更新文件索引…", "文書索引を更新中…", "문서 색인 업데이트 중…",
        "Dokumentindex wird aktualisiert…", "Mise à jour de l’index…", "Actualizando el índice…", "Atualizando o índice…", "جارٍ تحديث الفهرس…",
    ],
    DocPaused => [
        "Document indexing paused", "文档索引已暂停", "文件索引已暫停", "文書索引の更新を停止中", "문서 색인 일시 중지됨",
        "Dokumentindizierung pausiert", "Indexation suspendue", "Indexación en pausa", "Indexação pausada", "الفهرسة متوقفة مؤقتًا",
    ],
    DocUnavailable => [
        "unavailable folders", "个目录无法访问", "個資料夾無法存取", "個のフォルダが利用不可", "개 폴더에 접근할 수 없음",
        "Ordner nicht verfügbar", "dossiers indisponibles", "carpetas no disponibles", "pastas indisponíveis", "مجلدات غير متاحة",
    ],
    MenuOpen => [
        "Open", "打开", "開啟", "開く", "열기",
        "Öffnen", "Ouvrir", "Abrir", "Abrir", "فتح",
    ],
    MenuRevealFinder => [
        "Reveal in Finder", "在 Finder 中显示", "在 Finder 中顯示", "Finder で表示",
        "Finder에서 보기", "Im Finder anzeigen", "Afficher dans le Finder",
        "Mostrar en Finder", "Mostrar no Finder", "إظهار في Finder",
    ],
    MenuShowExplorer => [
        "Show in Explorer", "在资源管理器中显示", "在檔案總管中顯示", "エクスプローラーで表示",
        "탐색기에서 보기", "Im Explorer anzeigen", "Afficher dans l’Explorateur",
        "Mostrar en el Explorador", "Mostrar no Explorador", "إظهار في Explorer",
    ],
    MenuOpenContainingFolder => [
        "Open Containing Folder", "打开所在文件夹", "開啟所在資料夾", "含むフォルダを開く",
        "포함된 폴더 열기", "Enthaltenden Ordner öffnen", "Ouvrir le dossier parent",
        "Abrir carpeta contenedora", "Abrir pasta contenedora", "فتح المجلد المحتوي",
    ],
    MenuOpenInTerminal => [
        "Open in Terminal", "在终端中打开", "在終端機中開啟", "ターミナルで開く",
        "터미널에서 열기", "Im Terminal öffnen", "Ouvrir dans le Terminal",
        "Abrir en Terminal", "Abrir no Terminal", "فتح في الطرفية",
    ],
    MenuCopyPath => [
        "Copy Path", "复制路径", "複製路徑", "パスをコピー", "경로 복사",
        "Pfad kopieren", "Copier le chemin", "Copiar ruta", "Copiar caminho", "نسخ المسار",
    ],
    MenuCopyName => [
        "Copy Name", "复制名称", "複製名稱", "名前をコピー", "이름 복사",
        "Namen kopieren", "Copier le nom", "Copiar nombre", "Copiar nome", "نسخ الاسم",
    ],

    // ---- first run ----------------------------------------------------
    FirstRunHeading => [
        "WingFind has nothing to search yet", "飞寻 WingFind 还没有可搜索的内容",
        "飛尋 WingFind 還沒有可搜尋的內容", "WingFind にはまだ検索できるものがありません",
        "WingFind에 아직 검색할 내용이 없습니다", "WingFind hat noch nichts zu durchsuchen",
        "WingFind n’a encore rien à rechercher", "WingFind aún no tiene nada que buscar",
        "O WingFind ainda não tem nada para pesquisar", "لا يوجد لدى WingFind شيء للبحث فيه بعد",
    ],
    FirstRunContentHeading => [
        "Now reading what is inside those files", "现在开始读取这些文件里的内容",
        "現在開始讀取這些檔案裡的內容", "これからファイルの中身を読み取ります",
        "이제 파일 안의 내용을 읽습니다", "Jetzt werden die Inhalte dieser Dateien gelesen",
        "Lecture du contenu de ces fichiers", "Ahora se lee el contenido de esos archivos",
        "Agora lendo o conteúdo desses arquivos", "جارٍ الآن قراءة ما بداخل هذه الملفات",
    ],
    ScopeHomeLabel => [
        "My files", "我的文件", "我的檔案", "マイファイル", "내 파일",
        "Meine Dateien", "Mes fichiers", "Mis archivos", "Meus arquivos", "ملفاتي",
    ],
    ScopeHomeDetail => [
        "Documents and folders in your home directory.", "主目录中的文档和文件夹。",
        "主目錄中的文件與資料夾。", "ホームディレクトリ内のドキュメントとフォルダ。",
        "홈 디렉터리의 문서와 폴더입니다.", "Dokumente und Ordner in Ihrem Home-Verzeichnis.",
        "Documents et dossiers de votre dossier personnel.",
        "Documentos y carpetas de tu directorio personal.",
        "Documentos e pastas no seu diretório pessoal.",
        "المستندات والمجلدات في دليلك المنزلي.",
    ],
    ScopeVolumesLabel => [
        "All mounted drives", "所有已挂载卷", "所有已掛載磁碟", "マウント済みドライブ", "탑재된 모든 드라이브",
        "Alle eingebundenen Laufwerke", "Tous les lecteurs montés", "Todas las unidades montadas",
        "Todas as unidades montadas", "كل محركات الأقراص المثبتة",
    ],
    ScopeVolumesDetail => [
        "Index every mounted drive WingFind can read.", "索引飞寻可读取的所有已挂载卷。",
        "索引飛尋可讀取的所有已掛載磁碟。", "WingFind が読み取れるマウント済みドライブをすべて索引化します。",
        "WingFind에서 읽을 수 있는 모든 탑재된 드라이브를 인덱싱합니다.",
        "Alle eingebundenen Laufwerke indizieren, die WingFind lesen kann.",
        "Indexer tous les lecteurs montés que WingFind peut lire.",
        "Indexa todas las unidades montadas que WingFind puede leer.",
        "Indexe todas as unidades montadas que o WingFind pode ler.",
        "فهرسة جميع محركات الأقراص المثبتة التي يستطيع WingFind قراءتها.",
    ],
    ScopeDiskLabel => [
        "The whole disk", "整块磁盘", "整顆磁碟", "ディスク全体", "전체 디스크",
        "Die gesamte Festplatte", "Tout le disque", "Todo el disco", "O disco inteiro",
        "القرص بأكمله",
    ],
    ScopeDiskDetail => [
        "Your startup disk. Protected folders need permission.", "启动磁盘。受保护的文件夹需要权限。",
        "啟動磁碟。受保護的資料夾需要權限。", "起動ディスク。保護されたフォルダには権限が必要です。",
        "시동 디스크입니다. 보호된 폴더에는 권한이 필요합니다.",
        "Ihre Startfestplatte. Geschützte Ordner benötigen eine Berechtigung.",
        "Votre disque de démarrage. Les dossiers protégés nécessitent une autorisation.",
        "Tu disco de arranque. Las carpetas protegidas requieren permiso.",
        "Seu disco de inicialização. Pastas protegidas exigem permissão.",
        "قرص بدء التشغيل. المجلدات المحمية تحتاج إلى إذن.",
    ],
    FirstRunIntro => [
        "Choose where to search. WingFind builds the index once, then follows file changes.",
        "选择搜索范围。飞寻只建立一次索引，之后会跟随文件变化。",
        "選擇搜尋範圍。飛尋只建立一次索引，之後會跟隨檔案變更。",
        "検索する場所を選択してください。WingFind は一度インデックスを作成し、その後はファイルの変更に追従します。",
        "검색할 위치를 선택하세요. WingFind는 한 번 인덱스를 만들고 이후 파일 변경을 따라갑니다.",
        "Wählen Sie, wo gesucht werden soll. WingFind erstellt den Index einmal und verfolgt danach Dateiänderungen.",
        "Choisissez où rechercher. WingFind construit l’index une fois, puis suit les modifications des fichiers.",
        "Elige dónde buscar. WingFind crea el índice una vez y luego sigue los cambios de los archivos.",
        "Escolha onde pesquisar. O WingFind cria o índice uma vez e depois acompanha as alterações dos arquivos.",
        "اختر مكان البحث. ينشئ WingFind الفهرس مرة واحدة ثم يتابع تغييرات الملفات.",
    ],
    WillIndex => [
        "Will index: {0}", "将索引：{0}", "將索引：{0}", "索引対象: {0}", "인덱싱 대상: {0}",
        "Wird indiziert: {0}", "Indexera : {0}", "Se indexará: {0}", "Será indexado: {0}",
        "سيتم فهرسة: {0}",
    ],
    StartLabel => [
        "Build the index", "建立索引", "建立索引", "インデックスを作成", "인덱스 만들기",
        "Index erstellen", "Créer l’index", "Crear el índice", "Criar o índice", "إنشاء الفهرس",
    ],
    Indexing => [
        "Indexing…", "正在建立索引…", "正在建立索引…", "インデックス作成中…", "인덱싱 중…",
        "Indizierung läuft…", "Indexation…", "Indexando…", "Indexando…", "جارٍ إنشاء الفهرس…",
    ],
    ContentLabel => [
        "Also search inside files", "同时搜索文件内容", "同時搜尋檔案內容", "ファイルの中も検索する",
        "파일 내용도 검색", "Auch in Dateien suchen", "Rechercher aussi dans les fichiers",
        "Buscar también dentro de los archivos", "Pesquisar também dentro dos arquivos",
        "البحث داخل الملفات أيضًا",
    ],
    ContentDetail => [
        "Search the text in documents, notes and code. This adds a second indexing pass.",
        "搜索文档、笔记和代码中的文字。这会增加第二遍索引。",
        "搜尋文件、筆記與程式碼中的文字。這會增加第二遍索引。",
        "ドキュメント、メモ、コード内のテキストを検索します。これには 2 回目の索引処理が追加されます。",
        "문서, 메모, 코드의 텍스트를 검색합니다. 이 경우 두 번째 인덱싱 단계가 추가됩니다.",
        "Durchsuchen Sie Text in Dokumenten, Notizen und Code. Dies fügt einen zweiten Indizierungsdurchgang hinzu.",
        "Recherchez le texte dans les documents, notes et code. Cela ajoute une seconde passe d’indexation.",
        "Busca el texto en documentos, notas y código. Esto añade una segunda pasada de indexación.",
        "Pesquise o texto em documentos, notas e código. Isso adiciona uma segunda passagem de indexação.",
        "ابحث في نصوص المستندات والملاحظات والتعليمات البرمجية. يضيف ذلك مرور فهرسة ثانيًا.",
    ],
    PrivacyWarning => [
        "Without Full Disk Access, protected folders are indexed as empty.",
        "没有“完全磁盘访问权限”时，受保护的文件夹会被索引为空。",
        "沒有「完全磁碟存取權限」時，受保護的資料夾會被索引為空。",
        "フルディスクアクセスがない場合、保護されたフォルダは空として索引されます。",
        "전체 디스크 접근 권한이 없으면 보호된 폴더가 빈 것으로 인덱싱됩니다.",
        "Oh vollständigen Festplattenzugriff werden geschützte Ordner als leer indiziert.",
        "Sans accès complet au disque, les dossiers protégés sont indexés comme vides.",
        "Sin acceso completo al disco, las carpetas protegidas se indexan como vacías.",
        "Sem Acesso Total ao Disco, pastas protegidas são indexadas como vazias.",
        "بدون وصول كامل إلى القرص، تُفهرس المجلدات المحمية على أنها فارغة.",
    ],
    OpenPrivacy => [
        "Open Privacy settings", "打开隐私设置", "開啟隱私權設定", "プライバシー設定を開く",
        "개인정보 보호 설정 열기", "Datenschutzeinstellungen öffnen",
        "Ouvrir les réglages Confidentialité", "Abrir ajustes de Privacidad",
        "Abrir ajustes de Privacidade", "فتح إعدادات الخصوصية",
    ],
    StatusIndexingFailed => [
        "Indexing failed — {0}", "索引失败 —— {0}", "索引失敗 —— {0}",
        "インデックス作成に失敗しました — {0}", "인덱싱 실패 — {0}",
        "Indizierung fehlgeschlagen — {0}", "Échec de l’indexation — {0}",
        "Error al indexar — {0}", "Falha na indexação — {0}", "فشلت الفهرسة — {0}",
    ],
    StatusTextPassStopped => [
        "Text pass stopped — {0}", "文本索引已停止 —— {0}", "文字索引已停止 —— {0}",
        "テキスト処理が停止しました — {0}", "텍스트 단계 중지됨 — {0}",
        "Textdurchgang gestoppt — {0}", "Passe de texte arrêtée — {0}",
        "Pasada de texto detenida — {0}", "Passagem de texto interrompida — {0}",
        "توقف مرور النص — {0}",
    ],
    StatusScanRunning => [
        "{0} files, {1} folders · {2} s", "{0} 个文件，{1} 个文件夹 · {2} 秒",
        "{0} 個檔案，{1} 個資料夾 · {2} 秒", "{0} ファイル、{1} フォルダ · {2} 秒",
        "파일 {0}개, 폴더 {1}개 · {2}초", "{0} Dateien, {1} Ordner · {2} s",
        "{0} fichiers, {1} dossiers · {2} s", "{0} archivos, {1} carpetas · {2} s",
        "{0} arquivos, {1} pastas · {2} s", "{0} ملفًا، {1} مجلدًا · {2} ث",
    ],
    StatusScanDone => [
        "{0} files, {1} folders", "{0} 个文件，{1} 个文件夹", "{0} 個檔案，{1} 個資料夾",
        "{0} ファイル、{1} フォルダ", "파일 {0}개, 폴더 {1}개", "{0} Dateien, {1} Ordner",
        "{0} fichiers, {1} dossiers", "{0} archivos, {1} carpetas", "{0} arquivos, {1} pastas",
        "{0} ملفًا، {1} مجلدًا",
    ],
    StatusStarting => [
        "Starting…", "正在启动…", "正在啟動…", "起動中…", "시작 중…",
        "Wird gestartet…", "Démarrage…", "Iniciando…", "Iniciando…", "جارٍ البدء…",
    ],
    StatusNothingIndexed => [
        "Nothing indexed yet.", "尚未建立索引。", "尚未建立索引。", "まだ何も索引されていません。",
        "아직 인덱싱된 항목이 없습니다.", "Noch nichts indiziert.", "Rien n’est encore indexé.",
        "Aún no se ha indexado nada.", "Nada indexado ainda.", "لم تتم فهرسة أي شيء بعد.",
    ],
    StatusContentRunning => [
        "{0} of {1} files read · {2} s", "已读取 {0} / {1} 个文件 · {2} 秒",
        "已讀取 {0} / {1} 個檔案 · {2} 秒", "{1} ファイル中 {0} を読み取り済み · {2} 秒",
        "{1}개 중 {0}개 파일 읽음 · {2}초", "{0} von {1} Dateien gelesen · {2} s",
        "{0} fichiers lus sur {1} · {2} s", "{0} de {1} archivos leídos · {2} s",
        "{0} de {1} arquivos lidos · {2} s", "قُرئ {0} من {1} ملفًا · {2} ث",
    ],
    StatusContentRunningNoTotal => [
        "{0} files read · {1} s", "已读取 {0} 个文件 · {1} 秒", "已讀取 {0} 個檔案 · {1} 秒",
        "{0} ファイルを読み取り済み · {1} 秒", "파일 {0}개 읽음 · {1}초",
        "{0} Dateien gelesen · {1} s", "{0} fichiers lus · {1} s",
        "{0} archivos leídos · {1} s", "{0} arquivos lidos · {1} s", "قُرئ {0} ملفًا · {1} ث",
    ],
    StatusContentDone => [
        "{0} files read", "已读取 {0} 个文件", "已讀取 {0} 個檔案", "{0} ファイルを読み取り済み",
        "파일 {0}개 읽음", "{0} Dateien gelesen", "{0} fichiers lus", "{0} archivos leídos",
        "{0} arquivos lidos", "قُرئ {0} ملفًا",
    ],
    StatusReadingContents => [
        "Reading file contents…", "正在读取文件内容…", "正在讀取檔案內容…",
        "ファイルの内容を読み取っています…", "파일 내용을 읽는 중…",
        "Dateiinhalte werden gelesen…", "Lecture du contenu des fichiers…",
        "Leyendo el contenido de los archivos…", "Lendo o conteúdo dos arquivos…",
        "جارٍ قراءة محتوى الملفات…",
    ],
    StatusNothingRead => [
        "Nothing read yet.", "尚未读取任何内容。", "尚未讀取任何內容。", "まだ何も読み取っていません。",
        "아직 읽은 내용이 없습니다.", "Noch nichts gelesen.", "Rien n’a encore été lu.",
        "Aún no se ha leído nada.", "Nada lido ainda.", "لم تتم قراءة أي شيء بعد.",
    ],
    IndexerExited => [
        "The indexer exited with {0}. Try again or choose another folder.",
        "索引程序以 {0} 退出。请重试或选择其他文件夹。",
        "索引程式以 {0} 結束。請重試或選擇其他資料夾。",
        "インデクサーが {0} で終了しました。再試行するか、別のフォルダを選択してください。",
        "인덱서가 {0}(으)로 종료되었습니다. 다시 시도하거나 다른 폴더를 선택하세요.",
        "Der Indexer wurde mit {0} beendet. Versuchen Sie es erneut oder wählen Sie einen anderen Ordner.",
        "L’indexeur s’est arrêté avec le code {0}. Réessayez ou choisissez un autre dossier.",
        "El indexador terminó con {0}. Inténtalo de nuevo o elige otra carpeta.",
        "O indexador terminou com {0}. Tente novamente ou escolha outra pasta.",
        "انتهى المفهرس بالرمز {0}. حاول مرة أخرى أو اختر مجلدًا آخر.",
    ],
    TextPassExited => [
        "The text pass exited with {0} — file names are searchable, their contents are partly indexed.",
        "文本索引以 {0} 退出 —— 文件名仍可搜索，内容已部分索引。",
        "文字索引以 {0} 結束 —— 檔名仍可搜尋，內容已部分索引。",
        "テキスト処理が {0} で終了しました。ファイル名は検索でき、内容は一部のみ索引されています。",
        "텍스트 단계가 {0}(으)로 종료되었습니다. 파일 이름은 검색할 수 있고 내용은 일부만 인덱싱되었습니다.",
        "Der Textdurchgang wurde mit {0} beendet – Dateinamen sind durchsuchbar, ihre Inhalte teilweise indiziert.",
        "La passe de texte s’est arrêtée avec le code {0} — les noms de fichiers restent recherchables, leur contenu est partiellement indexé.",
        "La pasada de texto terminó con {0}: los nombres de archivo se pueden buscar, su contenido está parcialmente indexado.",
        "A passagem de texto terminou com {0} — os nomes dos arquivos são pesquisáveis, o conteúdo está parcialmente indexado.",
        "انتهى مرور النص بالرمز {0} — أسماء الملفات قابلة للبحث، ومحتواها مفهرس جزئيًا.",
    ],
    TextPassFailed => [
        "{0} File names are searchable; saved content progress is kept.",
        "{0} 文件名仍可搜索；已保存的内容索引进度会被保留。",
        "{0} 檔名仍可搜尋；已儲存的內容索引進度會被保留。",
        "{0} ファイル名は検索でき、保存された内容の進捗は保持されます。",
        "{0} 파일 이름은 검색할 수 있으며 저장된 내용 진행 상황은 유지됩니다.",
        "{0} Dateinamen sind durchsuchbar; der gespeicherte Inhaltsfortschritt bleibt erhalten.",
        "{0} Les noms de fichiers restent recherchables ; la progression enregistrée du contenu est conservée.",
        "{0} Los nombres de archivo se pueden buscar; se conserva el progreso guardado del contenido.",
        "{0} Os nomes dos arquivos são pesquisáveis; o progresso salvo do conteúdo é mantido.",
        "{0} أسماء الملفات قابلة للبحث؛ ويُحتفظ بتقدم المحتوى المحفوظ.",
    ],

    // ---- indexing job process -----------------------------------------
    Cancelled => [
        "Indexing stopped. Saved indexes are kept; you can retry when ready.",
        "索引已停止。已保存的索引会保留；准备好后可以重试。",
        "索引已停止。已儲存的索引會保留；準備好後可以重試。",
        "インデックス作成を停止しました。保存済みのインデックスは保持されます。準備ができたら再試行できます。",
        "인덱싱이 중지되었습니다. 저장된 인덱스는 유지되며 준비되면 다시 시도할 수 있습니다.",
        "Indizierung gestoppt. Gespeicherte Indizes bleiben erhalten; Sie können es erneut versuchen, wenn Sie bereit sind.",
        "Indexation arrêtée. Les index enregistrés sont conservés ; vous pouvez réessayer quand vous le souhaitez.",
        "Indexación detenida. Se conservan los índices guardados; puedes volver a intentarlo cuando quieras.",
        "Indexação interrompida. Os índices salvos são mantidos; você pode tentar novamente quando quiser.",
        "توقفت الفهرسة. تُحتفظ الفهارس المحفوظة؛ يمكنك المحاولة مرة أخرى عندما تكون جاهزًا.",
    ],
    CouldNotStartIndexing => [
        "Could not start indexing: {0}", "无法启动索引：{0}", "無法啟動索引：{0}",
        "インデックス作成を開始できませんでした: {0}", "인덱싱을 시작할 수 없습니다: {0}",
        "Indizierung konnte nicht gestartet werden: {0}", "Impossible de démarrer l’indexation : {0}",
        "No se pudo iniciar la indexación: {0}", "Não foi possível iniciar a indexação: {0}",
        "تعذر بدء الفهرسة: {0}",
    ],
    CouldNotReadProgress => [
        "Could not read indexing progress: {0}", "无法读取索引进度：{0}", "無法讀取索引進度：{0}",
        "インデックスの進捗を読み取れませんでした: {0}", "인덱싱 진행 상황을 읽을 수 없습니다: {0}",
        "Indizierungsfortschritt konnte nicht gelesen werden: {0}",
        "Impossible de lire la progression de l’indexation : {0}",
        "No se pudo leer el progreso de la indexación: {0}",
        "Não foi possível ler o progresso da indexação: {0}", "تعذر قراءة تقدم الفهرسة: {0}",
    ],
    CouldNotWaitIndexing => [
        "Could not wait for indexing: {0}", "无法等待索引完成：{0}", "無法等待索引完成：{0}",
        "インデックスの完了を待機できませんでした: {0}", "인덱싱 완료를 기다릴 수 없습니다: {0}",
        "Indizierung konnte nicht abgewartet werden: {0}",
        "Impossible d’attendre la fin de l’indexation : {0}",
        "No se pudo esperar a la indexación: {0}", "Não foi possível aguardar a indexação: {0}",
        "تعذر انتظار الفهرسة: {0}",
    ],

    // ---- settings -----------------------------------------------------
    LoadingIndexStatus => [
        "Loading index status…", "正在加载索引状态…", "正在載入索引狀態…",
        "インデックスの状態を読み込み中…", "인덱스 상태 불러오는 중…",
        "Indexstatus wird geladen…", "Chargement de l’état de l’index…",
        "Cargando estado del índice…", "Carregando status do índice…", "جارٍ تحميل حالة الفهرس…",
    ],
    ContentNotIndexedShort => [
        "File contents have not been indexed", "文件内容尚未索引", "檔案內容尚未索引",
        "ファイルの内容はまだ索引されていません", "파일 내용이 아직 인덱싱되지 않았습니다",
        "Dateiinhalte wurden nicht indiziert", "Le contenu des fichiers n’a pas été indexé",
        "No se ha indexado el contenido de los archivos", "O conteúdo dos arquivos não foi indexado",
        "لم تتم فهرسة محتوى الملفات",
    ],
    ContentCounts => [
        "{0} files indexed · {1} pending · {2} skipped · {3} failed",
        "已索引 {0} 个文件 · {1} 个待处理 · {2} 个已跳过 · {3} 个失败",
        "已索引 {0} 個檔案 · {1} 個待處理 · {2} 個已略過 · {3} 個失敗",
        "{0} ファイルを索引済み · 保留 {1} · スキップ {2} · 失敗 {3}",
        "파일 {0}개 인덱싱됨 · 대기 {1}개 · 건너뜀 {2}개 · 실패 {3}개",
        "{0} Dateien indiziert · {1} ausstehend · {2} übersprungen · {3} fehlgeschlagen",
        "{0} fichiers indexés · {1} en attente · {2} ignorés · {3} en échec",
        "{0} archivos indexados · {1} pendientes · {2} omitidos · {3} fallidos",
        "{0} arquivos indexados · {1} pendentes · {2} ignorados · {3} falharam",
        "فُهرس {0} ملفًا · {1} معلق · {2} متخطى · {3} فشل",
    ],
    AutoUpdatesAttention => [
        " · automatic updates need attention", " · 自动更新需要处理", " · 自動更新需要處理",
        " · 自動更新に注意が必要です", " · 자동 업데이트 확인 필요",
        " · automatische Aktualisierungen erfordern Aufmerksamkeit",
        " · les mises à jour automatiques nécessitent votre attention",
        " · las actualizaciones automáticas requieren atención",
        " · as atualizações automáticas precisam de atenção",
        " · التحديثات التلقائية تحتاج إلى انتباه",
    ],
    ContentStatusUnavailable => [
        "Content status unavailable. Rebuild file contents to recover.",
        "无法获取内容状态。请重建文件内容以恢复。", "無法取得內容狀態。請重建檔案內容以恢復。",
        "内容の状態を取得できません。ファイル内容を再構築して復元してください。",
        "내용 상태를 가져올 수 없습니다. 파일 내용을 다시 빌드하여 복구하세요.",
        "Inhaltsstatus nicht verfügbar. Bauen Sie die Dateiinhalte neu auf, um die Anzeige wiederherzustellen.",
        "État du contenu indisponible. Reconstruisez le contenu des fichiers pour le rétablir.",
        "Estado del contenido no disponible. Reconstruye el contenido de los archivos para recuperarlo.",
        "Status do conteúdo indisponível. Reconstrua o conteúdo dos arquivos para recuperar.",
        "حالة المحتوى غير متاحة. أعد بناء محتوى الملفات للاستعادة.",
    ],
    PreparingIndex => [
        "Preparing the index…", "正在准备索引…", "正在準備索引…", "インデックスを準備しています…",
        "인덱스 준비 중…", "Index wird vorbereitet…", "Préparation de l’index…",
        "Preparando el índice…", "Preparando o índice…", "جارٍ تجهيز الفهرس…",
    ],
    IndexBusy => [
        "The index is still busy. Try again when indexing has finished.",
        "索引仍在使用中。请在索引完成后重试。", "索引仍在使用中。請在索引完成後重試。",
        "インデックスはまだ使用中です。インデックス作成の完了後に再試行してください。",
        "인덱스가 아직 사용 중입니다. 인덱싱이 끝난 후 다시 시도하세요.",
        "Der Index ist noch beschäftigt. Versuchen Sie es erneut, wenn die Indizierung abgeschlossen ist.",
        "L’index est encore occupé. Réessayez une fois l’indexation terminée.",
        "El índice sigue ocupado. Inténtalo de nuevo cuando termine la indexación.",
        "O índice ainda está ocupado. Tente novamente quando a indexação terminar.",
        "الفهرس مشغول بعد. حاول مرة أخرى بعد انتهاء الفهرسة.",
    ],
    RootUnavailable => [
        "{0} is unavailable. Reconnect the disk and try again.",
        "{0} 不可用。请重新连接磁盘后重试。", "{0} 無法使用。請重新連接磁碟後重試。",
        "{0} を利用できません。ディスクを再接続して再試行してください。",
        "{0}을(를) 사용할 수 없습니다. 디스크를 다시 연결하고 시도하세요.",
        "{0} ist nicht verfügbar. Verbinden Sie die Festplatte erneut und versuchen Sie es noch einmal.",
        "{0} est indisponible. Reconnectez le disque et réessayez.",
        "{0} no está disponible. Vuelve a conectar el disco e inténtalo de nuevo.",
        "{0} não está disponível. Reconecte o disco e tente novamente.",
        "{0} غير متاح. أعد توصيل القرص وحاول مرة أخرى.",
    ],
    ProgressIndexingRoot => [
        "Indexing {0}…", "正在索引 {0}…", "正在索引 {0}…", "{0} をインデックス作成中…",
        "{0} 인덱싱 중…", "Indiziere {0}…", "Indexation de {0}…", "Indexando {0}…",
        "Indexando {0}…", "جارٍ فهرسة {0}…",
    ],
    ProgressReadingRoot => [
        "Reading file contents in {0}…", "正在读取 {0} 中的文件内容…", "正在讀取 {0} 中的檔案內容…",
        "{0} のファイル内容を読み取り中…", "{0}의 파일 내용을 읽는 중…",
        "Dateiinhalte in {0} werden gelesen…", "Lecture du contenu des fichiers dans {0}…",
        "Leyendo el contenido de los archivos en {0}…", "Lendo o conteúdo dos arquivos em {0}…",
        "جارٍ قراءة محتوى الملفات في {0}…",
    ],
    ProgressIndexingCounts => [
        "Indexing {0} · {1} files · {2} folders", "正在索引 {0} · {1} 个文件 · {2} 个文件夹",
        "正在索引 {0} · {1} 個檔案 · {2} 個資料夾", "{0} をインデックス作成中 · {1} ファイル · {2} フォルダ",
        "{0} 인덱싱 중 · 파일 {1}개 · 폴더 {2}개", "Indiziere {0} · {1} Dateien · {2} Ordner",
        "Indexation de {0} · {1} fichiers · {2} dossiers", "Indexando {0} · {1} archivos · {2} carpetas",
        "Indexando {0} · {1} arquivos · {2} pastas", "جارٍ فهرسة {0} · {1} ملفًا · {2} مجلدًا",
    ],
    ProgressReadingCounts => [
        "Reading contents · {0} / {1} files · {2} indexed",
        "正在读取内容 · {0} / {1} 个文件 · 已索引 {2}",
        "正在讀取內容 · {0} / {1} 個檔案 · 已索引 {2}",
        "内容を読み取り中 · {0} / {1} ファイル · {2} 索引済み",
        "내용 읽는 중 · 파일 {0} / {1} · {2}개 인덱싱됨",
        "Inhalte werden gelesen · {0} / {1} Dateien · {2} indiziert",
        "Lecture du contenu · {0} / {1} fichiers · {2} indexés",
        "Leyendo contenido · {0} / {1} archivos · {2} indexados",
        "Lendo conteúdo · {0} / {1} arquivos · {2} indexados",
        "جارٍ قراءة المحتوى · {0} / {1} ملفًا · فُهرس {2}",
    ],
    IndexingDidNotFinish => [
        "Indexing did not finish. Try again.", "索引未完成。请重试。", "索引未完成。請重試。",
        "インデックス作成が完了しませんでした。再試行してください。",
        "인덱싱이 완료되지 않았습니다. 다시 시도하세요.",
        "Die Indizierung wurde nicht abgeschlossen. Erneut versuchen.",
        "L’indexation ne s’est pas terminée. Réessayez.", "La indexación no terminó. Inténtalo de nuevo.",
        "A indexação não foi concluída. Tente novamente.", "لم تكتمل الفهرسة. حاول مرة أخرى.",
    ],
    CannotOpenFolder => [
        "Cannot open this folder: {0}", "无法打开此文件夹：{0}", "無法開啟此資料夾：{0}",
        "このフォルダを開けません: {0}", "이 폴더를 열 수 없습니다: {0}",
        "Dieser Ordner kann nicht geöffnet werden: {0}", "Impossible d’ouvrir ce dossier : {0}",
        "No se puede abrir esta carpeta: {0}", "Não foi possível abrir esta pasta: {0}",
        "تعذر فتح هذا المجلد: {0}",
    ],
    FolderOverlapsIndex => [
        "This folder overlaps the existing index at {0}.",
        "此文件夹与现有索引 {0} 重叠。", "此資料夾與現有索引 {0} 重疊。",
        "このフォルダは既存のインデックス {0} と重なっています。",
        "이 폴더는 기존 인덱스 {0}와(과) 겹칩니다.",
        "Dieser Ordner überschneidet sich mit dem vorhandenen Index unter {0}.",
        "Ce dossier chevauche l’index existant situé à {0}.",
        "Esta carpeta se superpone con el índice existente en {0}.",
        "Esta pasta se sobrepõe ao índice existente em {0}.",
        "يتداخل هذا المجلد مع الفهرس الموجود في {0}.",
    ],
    FolderNameConflict => [
        "This folder conflicts with an existing index name. Choose another folder.",
        "此文件夹与现有索引名称冲突。请选择其他文件夹。",
        "此資料夾與現有索引名稱衝突。請選擇其他資料夾。",
        "このフォルダは既存のインデックス名と競合します。別のフォルダを選択してください。",
        "이 폴더는 기존 인덱스 이름과 충돌합니다. 다른 폴더를 선택하세요.",
        "Dieser Ordner steht im Konflikt mit einem vorhandenen Indexnamen. Wählen Sie einen anderen Ordner.",
        "Ce dossier entre en conflit avec un nom d’index existant. Choisissez un autre dossier.",
        "Esta carpeta entra en conflicto con un nombre de índice existente. Elige otra carpeta.",
        "Esta pasta entra em conflito com um nome de índice existente. Escolha outra pasta.",
        "يتعارض هذا المجلد مع اسم فهرس موجود. اختر مجلدًا آخر.",
    ],
    ChangesApplied => [
        "Changes applied. The index is ready.", "更改已应用。索引已就绪。", "變更已套用。索引已就緒。",
        "変更を適用しました。インデックスの準備ができました。",
        "변경 사항이 적용되었습니다. 인덱스가 준비되었습니다.",
        "Änderungen angewendet. Der Index ist bereit.", "Modifications appliquées. L’index est prêt.",
        "Cambios aplicados. El índice está listo.", "Alterações aplicadas. O índice está pronto.",
        "طُبقت التغييرات. الفهرس جاهز.",
    ],
    PickExcludeFolder => [
        "Exclude folder", "排除文件夹", "排除資料夾", "フォルダを除外", "폴더 제외",
        "Ordner ausschließen", "Exclure le dossier", "Excluir carpeta", "Excluir pasta",
        "استثناء مجلد",
    ],
    PickIndexFolder => [
        "Index folder", "索引文件夹", "索引資料夾", "フォルダを索引", "폴더 인덱싱",
        "Ordner indizieren", "Indexer le dossier", "Indexar carpeta", "Indexar pasta",
        "فهرسة مجلد",
    ],
    ExclusionTooBroad => [
        "Choose a subfolder. This exclusion would remove an entire indexed folder.",
        "请选择子文件夹。此排除项会移除整个已索引的文件夹。",
        "請選擇子資料夾。此排除項目會移除整個已索引的資料夾。",
        "サブフォルダを選択してください。この除外は索引済みフォルダ全体を除外してしまいます。",
        "하위 폴더를 선택하세요. 이 제외 항목은 인덱싱된 폴더 전체를 제거합니다.",
        "Wählen Sie einen Unterordner. Dieser Ausschluss würde einen gesamten indizierten Ordner entfernen.",
        "Choisissez un sous-dossier. Cette exclusion supprimerait tout un dossier indexé.",
        "Elige una subcarpeta. Esta exclusión eliminaría una carpeta indexada completa.",
        "Escolha uma subpasta. Esta exclusão removeria uma pasta indexada inteira.",
        "اختر مجلدًا فرعيًا. سيؤدي هذا الاستثناء إلى إزالة مجلد مفهرس بالكامل.",
    ],
    NoFoldersIndexed => [
        "No folders indexed yet.", "尚未索引任何文件夹。", "尚未索引任何資料夾。",
        "まだフォルダが索引されていません。", "아직 인덱싱된 폴더가 없습니다.",
        "Noch keine Ordner indiziert.", "Aucun dossier indexé pour le moment.",
        "Aún no hay carpetas indexadas.", "Nenhuma pasta indexada ainda.",
        "لم تتم فهرسة أي مجلدات بعد.",
    ],
    Remove => [
        "Remove", "移除", "移除", "削除", "제거",
        "Entfernen", "Supprimer", "Quitar", "Remover", "إزالة",
    ],
    BackToSearch => [
        "Back to search", "返回搜索", "返回搜尋", "検索に戻る", "검색으로 돌아가기",
        "Zurück zur Suche", "Retour à la recherche", "Volver a la búsqueda",
        "Voltar à pesquisa", "العودة إلى البحث",
    ],
    StoppingIndexingReopening => [
        "Stopping indexing and reopening saved indexes…", "正在停止索引并重新打开已保存的索引…",
        "正在停止索引並重新開啟已儲存的索引…",
        "インデックス作成を停止し、保存済みのインデックスを再度開いています…",
        "인덱싱을 중지하고 저장된 인덱스를 다시 여는 중…",
        "Indizierung wird gestoppt und gespeicherte Indizes werden wieder geöffnet…",
        "Arrêt de l’indexation et réouverture des index enregistrés…",
        "Deteniendo la indexación y reabriendo los índices guardados…",
        "Interrompendo a indexação e reabrindo os índices salvos…",
        "جارٍ إيقاف الفهرسة وإعادة فتح الفهارس المحفوظة…",
    ],
    RetryTask => [
        "Retry task", "重试任务", "重試工作", "タスクを再試行", "작업 다시 시도",
        "Vorgang erneut versuchen", "Réessayer la tâche", "Reintentar tarea",
        "Tentar tarefa novamente", "إعادة محاولة المهمة",
    ],
    Appearance => [
        "Appearance", "外观", "外觀", "外観", "모양",
        "Darstellung", "Apparence", "Apariencia", "Aparência", "المظهر",
    ],
    ThemeSystem => [
        "System", "跟随系统", "跟隨系統", "システム", "시스템",
        "System", "Système", "Sistema", "Sistema", "النظام",
    ],
    ThemeLight => [
        "Light", "浅色", "淺色", "ライト", "라이트",
        "Hell", "Clair", "Claro", "Claro", "فاتح",
    ],
    ThemeDark => [
        "Dark", "深色", "深色", "ダーク", "다크",
        "Dunkel", "Sombre", "Oscuro", "Escuro", "داكن",
    ],
    ChangesApplyImmediately => [
        "Changes apply immediately and are saved automatically.",
        "更改会立即生效并自动保存。", "變更會立即生效並自動儲存。",
        "変更はすぐに反映され、自動的に保存されます。",
        "변경 사항은 즉시 적용되고 자동으로 저장됩니다.",
        "Änderungen werden sofort angewendet und automatisch gespeichert.",
        "Les modifications s’appliquent immédiatement et sont enregistrées automatiquement.",
        "Los cambios se aplican de inmediato y se guardan automáticamente.",
        "As alterações são aplicadas imediatamente e salvas automaticamente.",
        "تُطبّق التغييرات فورًا وتُحفظ تلقائيًا.",
    ],
    IndexedFolders => [
        "Indexed folders", "已索引的文件夹", "已索引的資料夾", "索引済みフォルダ", "인덱싱된 폴더",
        "Indizierte Ordner", "Dossiers indexés", "Carpetas indexadas", "Pastas indexadas",
        "المجلدات المفهرسة",
    ],
    AddFolder => [
        "Add folder…", "添加文件夹…", "新增資料夾…", "フォルダを追加…", "폴더 추가…",
        "Ordner hinzufügen…", "Ajouter un dossier…", "Añadir carpeta…", "Adicionar pasta…",
        "إضافة مجلد…",
    ],
    ExcludedFolders => [
        "Excluded folders", "已排除的文件夹", "已排除的資料夾", "除外フォルダ", "제외된 폴더",
        "Ausgeschlossene Ordner", "Dossiers exclus", "Carpetas excluidas", "Pastas excluídas",
        "المجلدات المستثناة",
    ],
    ExclusionRebuilds => [
        "Adding or removing an exclusion rebuilds your indexes.",
        "添加或移除排除项会重建你的索引。", "新增或移除排除項目會重建你的索引。",
        "除外を追加または削除すると、インデックスが再構築されます。",
        "제외 항목을 추가하거나 제거하면 인덱스가 다시 빌드됩니다.",
        "Hinzufügen oder Entfernen eines Ausschlusses baut Ihre Indizes neu auf.",
        "Ajouter ou supprimer une exclusion reconstruit vos index.",
        "Añadir o quitar una exclusión reconstruye tus índices.",
        "Adicionar ou remover uma exclusão reconstrói seus índices.",
        "تؤدي إضافة استثناء أو إزالته إلى إعادة بناء فهارسك.",
    ],
    ExcludeFolder => [
        "Exclude folder…", "排除文件夹…", "排除資料夾…", "フォルダを除外…", "폴더 제외…",
        "Ordner ausschließen…", "Exclure un dossier…", "Excluir carpeta…", "Excluir pasta…",
        "استثناء مجلد…",
    ],
    GlobalShortcut => [
        "Global shortcut", "全局快捷键", "全域快速鍵", "グローバルショートカット", "전역 단축키",
        "Globaler Kurzbefehl", "Raccourci global", "Atajo global", "Atalho global", "اختصار عام",
    ],
    ShortcutExample => [
        "For example, cmd+alt+k on Mac or ctrl+shift+space on Windows and Linux.",
        "例如 Mac 上的 cmd+alt+k，或 Windows 和 Linux 上的 ctrl+shift+space。",
        "例如 Mac 上的 cmd+alt+k，或 Windows 與 Linux 上的 ctrl+shift+space。",
        "例: Mac では cmd+alt+k、Windows と Linux では ctrl+shift+space。",
        "예: Mac에서는 cmd+alt+k, Windows와 Linux에서는 ctrl+shift+space.",
        "Zum Beispiel cmd+alt+k auf dem Mac oder ctrl+shift+space unter Windows und Linux.",
        "Par exemple cmd+alt+k sur Mac ou ctrl+shift+space sous Windows et Linux.",
        "Por ejemplo, cmd+alt+k en Mac o ctrl+shift+space en Windows y Linux.",
        "Por exemplo, cmd+alt+k no Mac ou ctrl+shift+space no Windows e Linux.",
        "مثال: cmd+alt+k على Mac أو ctrl+shift+space على Windows وLinux.",
    ],
    AutoUpdateOn => [
        "✓ Automatically update file contents", "✓ 自动更新文件内容", "✓ 自動更新檔案內容",
        "✓ ファイルの内容を自動更新", "✓ 파일 내용 자동 업데이트",
        "✓ Dateiinhalte automatisch aktualisieren",
        "✓ Mettre à jour automatiquement le contenu des fichiers",
        "✓ Actualizar automáticamente el contenido de los archivos",
        "✓ Atualizar automaticamente o conteúdo dos arquivos",
        "✓ تحديث محتوى الملفات تلقائيًا",
    ],
    AutoUpdateOff => [
        "Automatically update file contents", "自动更新文件内容", "自動更新檔案內容",
        "ファイルの内容を自動更新", "파일 내용 자동 업데이트",
        "Dateiinhalte automatisch aktualisieren",
        "Mettre à jour automatiquement le contenu des fichiers",
        "Actualizar automáticamente el contenido de los archivos",
        "Atualizar automaticamente o conteúdo dos arquivos",
        "تحديث محتوى الملفات تلقائيًا",
    ],
    SavePreferences => [
        "Save preferences", "保存偏好设置", "儲存偏好設定", "設定を保存", "환경 설정 저장",
        "Einstellungen speichern", "Enregistrer les préférences", "Guardar preferencias",
        "Salvar preferências", "حفظ التفضيلات",
    ],
    RebuildIndex => [
        "Rebuild index", "重建索引", "重建索引", "インデックスを再構築", "인덱스 다시 빌드",
        "Index neu aufbauen", "Reconstruire l’index", "Reconstruir índice", "Reconstruir índice",
        "إعادة بناء الفهرس",
    ],
    IndexFileContents => [
        "Index file contents", "索引文件内容", "索引檔案內容", "ファイル内容を索引",
        "파일 내용 인덱싱", "Dateiinhalte indizieren", "Indexer le contenu des fichiers",
        "Indexar contenido de archivos", "Indexar conteúdo dos arquivos", "فهرسة محتوى الملفات",
    ],
    Language => [
        "Language", "语言", "語言", "言語", "언어",
        "Sprache", "Langue", "Idioma", "Idioma", "اللغة",
    ],
    LanguageSystem => [
        "System language", "跟随系统", "跟隨系統", "システム言語", "시스템 언어",
        "Systemsprache", "Langue du système", "Idioma del sistema", "Idioma do sistema",
        "لغة النظام",
    ],

    // ---- filter bar ---------------------------------------------------
    FilterAnyType => [
        "Any type", "任意类型", "任意類型", "すべての種類", "모든 유형",
        "Alle Typen", "Tous les types", "Cualquier tipo", "Qualquer tipo", "أي نوع",
    ],
    FilterDocuments => [
        "Documents", "文档", "文件", "ドキュメント", "문서",
        "Dokumente", "Documents", "Documentos", "Documentos", "مستندات",
    ],
    FilterImages => [
        "Images", "图片", "圖片", "画像", "이미지",
        "Bilder", "Images", "Imágenes", "Imagens", "صور",
    ],
    FilterVideo => [
        "Video", "视频", "影片", "動画", "동영상",
        "Videos", "Vidéos", "Vídeo", "Vídeo", "فيديو",
    ],
    FilterAudio => [
        "Audio", "音频", "音訊", "音声", "오디오",
        "Audio", "Audio", "Audio", "Áudio", "صوت",
    ],
    FilterCode => [
        "Code", "代码", "程式碼", "コード", "코드",
        "Code", "Code", "Código", "Código", "تعليمات برمجية",
    ],
    FilterFolders => [
        "Folders", "文件夹", "資料夾", "フォルダ", "폴더",
        "Ordner", "Dossiers", "Carpetas", "Pastas", "مجلدات",
    ],
    FilterAnySize => [
        "Any size", "任意大小", "任意大小", "すべてのサイズ", "모든 크기",
        "Alle Größen", "Toutes tailles", "Cualquier tamaño", "Qualquer tamanho", "أي حجم",
    ],
    FilterOver1MB => [
        "Over 1 MB", "超过 1 MB", "超過 1 MB", "1 MB 超", "1MB 초과",
        "Über 1 MB", "Plus de 1 Mo", "Más de 1 MB", "Mais de 1 MB", "أكبر من 1 ميغابايت",
    ],
    FilterOver100MB => [
        "Over 100 MB", "超过 100 MB", "超過 100 MB", "100 MB 超", "100MB 초과",
        "Über 100 MB", "Plus de 100 Mo", "Más de 100 MB", "Mais de 100 MB",
        "أكبر من 100 ميغابايت",
    ],
    FilterOver1GB => [
        "Over 1 GB", "超过 1 GB", "超過 1 GB", "1 GB 超", "1GB 초과",
        "Über 1 GB", "Plus de 1 Go", "Más de 1 GB", "Mais de 1 GB", "أكبر من 1 غيغابايت",
    ],
    FilterUnder1MB => [
        "Under 1 MB", "小于 1 MB", "小於 1 MB", "1 MB 未満", "1MB 미만",
        "Unter 1 MB", "Moins de 1 Mo", "Menos de 1 MB", "Menos de 1 MB",
        "أصغر من 1 ميغابايت",
    ],
    FilterAnyTime => [
        "Any time", "任意时间", "任意時間", "すべての期間", "모든 시간",
        "Beliebiger Zeitraum", "Toute période", "Cualquier fecha", "Qualquer data", "أي وقت",
    ],
    FilterLastDay => [
        "Last day", "最近一天", "最近一天", "過去 1 日", "최근 1일",
        "Letzter Tag", "Dernier jour", "Último día", "Último dia", "آخر يوم",
    ],
    FilterLast7Days => [
        "Last 7 days", "最近 7 天", "最近 7 天", "過去 7 日", "최근 7일",
        "Letzte 7 Tage", "7 derniers jours", "Últimos 7 días", "Últimos 7 dias", "آخر 7 أيام",
    ],
    FilterLast30Days => [
        "Last 30 days", "最近 30 天", "最近 30 天", "過去 30 日", "최근 30일",
        "Letzte 30 Tage", "30 derniers jours", "Últimos 30 días", "Últimos 30 dias", "آخر 30 يومًا",
    ],
    PickSearchFolder => [
        "Search inside folder", "在文件夹内搜索", "在資料夾內搜尋", "フォルダ内を検索",
        "폴더 내에서 검색", "Im Ordner suchen", "Rechercher dans le dossier",
        "Buscar dentro de la carpeta", "Pesquisar dentro da pasta", "البحث داخل المجلد",
    ],
    FilterFolder => [
        "Folder: {0}", "文件夹：{0}", "資料夾：{0}", "フォルダ: {0}", "폴더: {0}",
        "Ordner: {0}", "Dossier : {0}", "Carpeta: {0}", "Pasta: {0}", "المجلد: {0}",
    ],
    FilterInFolder => [
        "In folder…", "在文件夹中…", "在資料夾中…", "フォルダ内…", "폴더 내…",
        "Im Ordner…", "Dans un dossier…", "En carpeta…", "Na pasta…", "داخل مجلد…",
    ],
    ClearFilters => [
        "Clear filters", "清除筛选", "清除篩選", "フィルタをクリア", "필터 지우기",
        "Filter löschen", "Effacer les filtres", "Borrar filtros", "Limpar filtros",
        "مسح عوامل التصفية",
    ],

    // ---- tray ---------------------------------------------------------
    TrayShow => [
        "Show WingFind", "显示飞寻 WingFind", "顯示飛尋 WingFind", "WingFind を表示", "WingFind 보기",
        "WingFind anzeigen", "Afficher WingFind", "Mostrar WingFind", "Mostrar WingFind",
        "إظهار WingFind",
    ],
    TrayQuit => [
        "Quit WingFind", "退出飞寻 WingFind", "結束飛尋 WingFind", "WingFind を終了", "WingFind 종료",
        "WingFind beenden", "Quitter WingFind", "Salir de WingFind", "Encerrar WingFind",
        "إنهاء WingFind",
    ],

    // ---- shortcut errors ----------------------------------------------
    WaylandUnsupported => [
        "Global shortcuts on Wayland need the desktop portal, which is not available here. Launch WingFind from your desktop or app menu instead.",
        "Wayland 上的全局快捷键需要桌面门户，但当前环境不可用。请从桌面或应用菜单启动飞寻 WingFind。",
        "Wayland 上的全域快速鍵需要桌面入口，但目前無法使用。請從桌面或應用程式選單啟動飛尋 WingFind。",
        "Wayland のグローバルショートカットにはデスクトップポータルが必要ですが、ここでは利用できません。代わりにデスクトップやアプリメニューから WingFind を起動してください。",
        "Wayland의 전역 단축키는 데스크톱 포털이 필요하지만 여기서는 사용할 수 없습니다. 대신 데스크톱이나 앱 메뉴에서 WingFind를 실행하세요.",
        "Globale Kurzbefehle unter Wayland benötigen das Desktop-Portal, das hier nicht verfügbar ist. Starten Sie WingFind stattdessen über den Desktop oder das Anwendungsmenü.",
        "Les raccourcis globaux sous Wayland nécessitent le portail du bureau, indisponible ici. Lancez plutôt WingFind depuis le bureau ou le menu des applications.",
        "Los atajos globales en Wayland requieren el portal del escritorio, que no está disponible aquí. Inicia WingFind desde el escritorio o el menú de aplicaciones.",
        "Atalhos globais no Wayland exigem o portal da área de trabalho, que não está disponível aqui. Inicie o WingFind pela área de trabalho ou pelo menu de aplicativos.",
        "تحتاج الاختصارات العامة في Wayland إلى بوابة سطح المكتب، وهي غير متاحة هنا. شغّل WingFind من سطح المكتب أو قائمة التطبيقات بدلًا من ذلك.",
    ],
    PortalShortcutFailed => [
        "The desktop portal did not bind the shortcut: {0}. Launch WingFind from your desktop or app menu to open the window.",
        "桌面门户未能绑定快捷键：{0}。请从桌面或应用菜单启动飞寻 WingFind 来打开窗口。",
        "桌面入口未能綁定快速鍵：{0}。請從桌面或應用程式選單啟動飛尋 WingFind 來開啟視窗。",
        "デスクトップポータルがショートカットを登録できませんでした: {0}。WingFind をデスクトップやアプリメニューから起動してウィンドウを開いてください。",
        "데스크톱 포털이 단축키를 등록하지 못했습니다: {0}. 데스크톱이나 앱 메뉴에서 WingFind를 실행해 창을 여세요.",
        "Das Desktop-Portal konnte den Kurzbefehl nicht zuweisen: {0}. Starten Sie WingFind über den Desktop oder das Anwendungsmenü, um das Fenster zu öffnen.",
        "Le portail du bureau n’a pas pu associer le raccourci : {0}. Lancez WingFind depuis le bureau ou le menu des applications pour ouvrir la fenêtre.",
        "El portal del escritorio no pudo asignar el atajo: {0}. Inicia WingFind desde el escritorio o el menú de aplicaciones para abrir la ventana.",
        "O portal da área de trabalho não vinculou o atalho: {0}. Inicie o WingFind pela área de trabalho ou pelo menu de aplicativos para abrir a janela.",
        "تعذّر على بوابة سطح المكتب ربط الاختصار: {0}. شغّل WingFind من سطح المكتب أو قائمة التطبيقات لفتح النافذة.",
    ],
    PortalShortcutManaged => [
        "On Wayland the shortcut is managed by the desktop portal; change it in your system's keyboard settings.",
        "在 Wayland 上快捷键由桌面门户管理，请在系统键盘设置中修改。",
        "在 Wayland 上快速鍵由桌面入口管理，請在系統鍵盤設定中修改。",
        "Wayland ではショートカットはデスクトップポータルが管理します。システムのキーボード設定で変更してください。",
        "Wayland에서는 데스크톱 포털이 단축키를 관리합니다. 시스템 키보드 설정에서 변경하세요.",
        "Unter Wayland wird der Kurzbefehl vom Desktop-Portal verwaltet; ändern Sie ihn in den Tastatureinstellungen Ihres Systems.",
        "Sous Wayland, le raccourci est géré par le portail du bureau ; modifiez-le dans les paramètres clavier de votre système.",
        "En Wayland, el atajo lo gestiona el portal del escritorio; cámbialo en la configuración de teclado del sistema.",
        "No Wayland, o atalho é gerenciado pelo portal da área de trabalho; altere-o nas configurações de teclado do sistema.",
        "في Wayland تدير بوابة سطح المكتب الاختصارَ؛ غيّره من إعدادات لوحة المفاتيح في النظام.",
    ],
    HotkeyInvalidSpec => [
        "hotkey {0}: {1}", "快捷键 {0}：{1}", "快速鍵 {0}：{1}", "ホットキー {0}: {1}",
        "단축키 {0}: {1}", "Tastenkürzel {0}: {1}", "raccourci {0} : {1}", "atajo {0}: {1}",
        "atalho {0}: {1}", "الاختصار {0}: {1}",
    ],
    HotkeyManager => [
        "hotkey manager: {0}", "快捷键管理器：{0}", "快速鍵管理員：{0}",
        "ホットキーマネージャー: {0}", "단축키 관리자: {0}", "Tastenkürzel-Manager: {0}",
        "gestionnaire de raccourcis : {0}", "gestor de atajos: {0}", "gerenciador de atalhos: {0}",
        "مدير الاختصارات: {0}",
    ],
    HotkeyCannotRegister => [
        "cannot register {0}: {1}", "无法注册 {0}：{1}", "無法註冊 {0}：{1}",
        "{0} を登録できません: {1}", "{0}을(를) 등록할 수 없습니다: {1}",
        "{0} kann nicht registriert werden: {1}", "impossible d’enregistrer {0} : {1}",
        "no se puede registrar {0}: {1}", "não foi possível registrar {0}: {1}",
        "تعذر تسجيل {0}: {1}",
    ],
    HotkeyThread => [
        "hotkey thread: {0}", "快捷键线程：{0}", "快速鍵執行緒：{0}", "ホットキースレッド: {0}",
        "단축키 스레드: {0}", "Tastenkürzel-Thread: {0}", "thread de raccourci : {0}",
        "hilo de atajos: {0}", "thread de atalho: {0}", "خيط الاختصار: {0}",
    ],
    ShortcutInvalid => [
        "Invalid shortcut: {0}", "快捷键无效：{0}", "快速鍵無效：{0}", "無効なショートカット: {0}",
        "잘못된 단축키: {0}", "Ungültiger Kurzbefehl: {0}", "Raccourci non valide : {0}",
        "Atajo no válido: {0}", "Atalho inválido: {0}", "اختصار غير صالح: {0}",
    ],
    ShortcutUnavailable => [
        "Shortcut unavailable: {0}", "快捷键不可用：{0}", "快速鍵無法使用：{0}",
        "ショートカットを利用できません: {0}", "단축키를 사용할 수 없습니다: {0}",
        "Kurzbefehl nicht verfügbar: {0}", "Raccourci indisponible : {0}",
        "Atajo no disponible: {0}", "Atalho indisponível: {0}", "الاختصار غير متاح: {0}",
    ],
    ShortcutChangeFailed => [
        "Could not change shortcut: {0}", "无法更改快捷键：{0}", "無法變更快速鍵：{0}",
        "ショートカットを変更できませんでした: {0}", "단축키를 변경할 수 없습니다: {0}",
        "Kurzbefehl konnte nicht geändert werden: {0}",
        "Impossible de modifier le raccourci : {0}", "No se pudo cambiar el atajo: {0}",
        "Não foi possível alterar o atalho: {0}", "تعذر تغيير الاختصار: {0}",
    ],
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Placeholders in `s`, sorted, as `{0}`-style tokens.
    fn placeholders(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let bytes = s.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{' {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if j > i + 1 && j < bytes.len() && bytes[j] == b'}' {
                    out.push(s[i..=j].to_string());
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
        out.sort();
        out
    }

    #[test]
    fn every_key_has_text_in_every_language() {
        for &key in ALL_KEYS {
            for language in Language::ALL {
                let value = text(language, key);
                assert!(
                    !value.trim().is_empty(),
                    "{key:?} is empty in {}",
                    language.code()
                );
            }
        }
    }

    /// A translation that drops or renumbers a placeholder either panics at
    /// runtime or silently loses a number; this is the test that makes the
    /// table safe to edit without reading all ten columns.
    #[test]
    fn translations_keep_the_placeholders_of_the_english_string() {
        for &key in ALL_KEYS {
            let expected = placeholders(english(key));
            for language in Language::ALL {
                let got = placeholders(text(language, key));
                assert_eq!(
                    got,
                    expected,
                    "{key:?} in {}: {got:?} != {expected:?}",
                    language.code()
                );
            }
        }
    }

    #[test]
    fn language_codes_and_locale_tags_map_to_the_right_column() {
        assert_eq!(Language::from_code("en-US"), Some(Language::En));
        assert_eq!(Language::from_code("zh_CN.UTF-8"), Some(Language::Zh));
        assert_eq!(Language::from_code("zh-Hans-CN"), Some(Language::Zh));
        assert_eq!(Language::from_code("zh-TW"), Some(Language::ZhTw));
        assert_eq!(Language::from_code("zh-Hant"), Some(Language::ZhTw));
        assert_eq!(Language::from_code("zh_HK"), Some(Language::ZhTw));
        assert_eq!(Language::from_code("pt-BR"), Some(Language::Pt));
        assert_eq!(Language::from_code("ja-JP"), Some(Language::Ja));
        assert_eq!(Language::from_code("ko-KR"), Some(Language::Ko));
        assert_eq!(Language::from_code("ar-EG"), Some(Language::Ar));
        assert_eq!(Language::from_code("C"), None);
        assert_eq!(Language::from_code("xx"), None);
        for language in Language::ALL {
            assert_eq!(Language::from_code(language.code()), Some(language));
            assert!(!language.native_name().is_empty());
        }
        assert!(Language::Ar.is_rtl());
        assert!(!Language::En.is_rtl());
    }

    #[test]
    fn placeholders_are_substituted_in_the_translators_order() {
        // The English string is "{0} of {1} files read · {2} s"; Japanese puts
        // the total first, so `{1}` must land in front of `{0}`.
        assert_eq!(
            format_for(
                Language::En,
                Key::StatusContentRunning,
                &["1,234", "58,900", "12"]
            ),
            "1,234 of 58,900 files read · 12 s"
        );
        assert_eq!(
            format_for(
                Language::Ja,
                Key::StatusContentRunning,
                &["1,234", "58,900", "12"]
            ),
            "58,900 ファイル中 1,234 を読み取り済み · 12 秒"
        );
        assert_eq!(
            format_for(Language::En, Key::StatusShown, &["200", "+", "3,070,499"]),
            "200+ shown · 3,070,499 indexed"
        );
        // A missing argument is left as written rather than panicking: a
        // wrong-arity call site is a bug, not a reason to take the window down.
        assert_eq!(
            format_for(Language::En, Key::WillIndex, &[]),
            "Will index: {0}"
        );
    }

    #[test]
    fn resolving_a_setting_falls_back_to_the_system_locale() {
        // An explicit language wins; "system" and absent both go through
        // detection, which on a machine with no locale gives English.
        assert_eq!(resolve(Some("de")), Language::De);
        assert_eq!(resolve(Some("zh-TW")), Language::ZhTw);
        assert_eq!(resolve(Some("klingon")), detect());
        assert_eq!(resolve(Some("system")), detect());
        assert_eq!(resolve(None), detect());
    }
}
