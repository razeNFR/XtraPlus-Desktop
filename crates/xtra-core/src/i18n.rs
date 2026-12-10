/// Lightweight FR / EN localization helper extensible to community translation files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Fr,
    En,
}

impl Lang {
    pub fn from_code(code: &str) -> Self {
        if code.to_lowercase().starts_with("en") {
            Self::En
        } else {
            Self::Fr
        }
    }

    pub fn home(self) -> &'static str {
        match self { Self::Fr => "Accueil", Self::En => "Home" }
    }
    pub fn browse(self) -> &'static str {
        match self { Self::Fr => "Parcourir", Self::En => "Browse" }
    }
    pub fn following(self) -> &'static str {
        match self { Self::Fr => "Suivis", Self::En => "Following" }
    }
    pub fn multistream(self) -> &'static str {
        match self { Self::Fr => "Multi-Stream", Self::En => "Multi-Stream" }
    }
    pub fn stats(self) -> &'static str {
        match self { Self::Fr => "Statistiques", Self::En => "Statistics" }
    }
    pub fn settings(self) -> &'static str {
        match self { Self::Fr => "Paramètres", Self::En => "Settings" }
    }
    pub fn search_placeholder(self) -> &'static str {
        match self {
            Self::Fr => "Rechercher une chaîne, catégorie ou coller un lien twitch.tv… (Ctrl+K)",
            Self::En => "Search channel, category, or paste twitch.tv URL… (Ctrl+K)",
        }
    }
}
