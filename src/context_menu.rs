// Local copy actions. No navigation or network request is made by this menu.
const CHAT_MENU_WIDTH: f32 = 310.;
const CHAT_MENU_ROW: f32 = 34.;
const CHAT_MENU_PADDING: f32 = 7.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatCopyAction {
    Id,
    Link,
    Title,
    Markdown,
    Export,
    Directory,
}

impl ChatCopyAction {
    fn label(self) -> &'static str {
        match self {
            Self::Id => "Copy chat ID",
            Self::Link => "Copy deeplink",
            Self::Title => "Copy chat title",
            Self::Markdown => "Copy as Markdown",
            Self::Export => "Export chat… (PDF / MD / TXT / HTML)",
            Self::Directory => "Copy working directory",
        }
    }
}

struct ChatMenu {
    remote: bool,
    id: String,
    title: String,
    directory: String,
    x: f32,
    y: f32,
    cursor: usize,
}
impl ChatMenu {
    fn provider(&self) -> Provider {
        Provider::of(&self.id)
    }

    fn actions(&self) -> &'static [ChatCopyAction] {
        use ChatCopyAction::*;
        if self.remote {return &[Id, Link, Title];}
        match self.provider() {
            Provider::Codex => &[Id, Link, Title, Markdown, Directory],
            Provider::Antigravity => &[Id, Title, Markdown, Export],
            Provider::Claude => &[Id, Title],
        }
    }

    fn height(&self) -> f32 {
        CHAT_MENU_ROW * self.actions().len() as f32 + CHAT_MENU_PADDING * 2.
    }

    fn enabled(&self, action: ChatCopyAction) -> bool {
        self.actions().contains(&action) && match action {
            ChatCopyAction::Title => !self.title.trim().is_empty(),
            ChatCopyAction::Directory => !self.directory.is_empty(),
            _ => true,
        }
    }

    fn text(&self, action: ChatCopyAction) -> Option<String> {
        if !self.enabled(action) { return None; }
        match action {
            ChatCopyAction::Id => Some(match self.provider() {
                Provider::Codex if !self.id.starts_with("codex:") => format!("codex:{}", self.id),
                _ => self.id.clone(),
            }),
            ChatCopyAction::Link => Some(format!(
                "codex://threads/{}", self.id.strip_prefix("codex:").unwrap_or(&self.id),
            )),
            ChatCopyAction::Title => Some(self.title.clone()),
            ChatCopyAction::Directory => Some(self.directory.clone()),
            ChatCopyAction::Markdown | ChatCopyAction::Export => None,
        }
    }
}
unsafe fn copy_clipboard(owner:HWND,text:&str)->Result<()> {
    use windows::Win32::System::{DataExchange::*,Memory::*};
    let text=wide(text);
    let memory=GlobalAlloc(GMEM_MOVEABLE,text.len()*2)?;
    let pointer=GlobalLock(memory);
    if pointer.is_null(){let _=GlobalFree(memory);anyhow::bail!("Cannot allocate clipboard text");}
    std::ptr::copy_nonoverlapping(text.as_ptr(),pointer as *mut u16,text.len());
    let _=GlobalUnlock(memory);
    if let Err(error)=OpenClipboard(owner){let _=GlobalFree(memory);return Err(error.into());}
    let result=(||->Result<()> {EmptyClipboard()?;SetClipboardData(13,HANDLE(memory.0))?;Ok(())})();
    let _=CloseClipboard();
    if result.is_err(){let _=GlobalFree(memory);}
    result
}
impl App {
    unsafe fn set_copy_note(&mut self,note:String){
        self.copy_note=note;self.copy_note_until=Instant::now()+std::time::Duration::from_secs(10);
        let _=InvalidateRect(self.popup,None,false);
    }
    unsafe fn start_chat_copy(&mut self, menu: &ChatMenu) {
        if self.chat_copy.is_some(){return;}
        let (paths,id,title)=(self.paths.clone(),menu.id.strip_prefix("codex:").unwrap_or(&menu.id).to_owned(),menu.title.clone());
        let (tx,rx)=std::sync::mpsc::sync_channel(1);self.chat_copy=Some(rx);
        self.set_copy_note("Preparing Markdown…".into());
        let ag=menu.provider()==Provider::Antigravity;
        std::thread::spawn(move||{
            let result=if ag {crate::antigravity::export::markdown(&id,&title)}
                else {data::Store::new(&paths).markdown(&id,&title)};
            let _=tx.send(result.map_err(|e|format!("{e:#}")));
        });
    }
    unsafe fn start_chat_export(&mut self, menu:&ChatMenu) {
        if self.chat_export.is_some(){return;}
        let (key,title,runtime)=(menu.id.clone(),menu.title.clone(),self.paths.runtime.clone());
        let (tx,rx)=std::sync::mpsc::sync_channel(1);
        self.chat_export=Some(rx);
        let zh=crate::locale::chinese();
        self.set_copy_note(if zh{"正在导出会话…"}else{"Exporting chat…"}.into());
        std::thread::spawn(move||{
            let result=crate::antigravity::export::choose_and_save(&key,&title,&runtime,zh);
            let _=tx.send(result.map_err(|e|format!("{e:#}")));
        });
    }
    unsafe fn finish_chat_export(&mut self){
        let Some(rx)=&self.chat_export else{return};
        let result=match rx.try_recv(){
            Ok(value)=>value,
            Err(std::sync::mpsc::TryRecvError::Empty)=>return,
            Err(_)=>Err("Export worker stopped".into()),
        };
        self.chat_export=None;
        let zh=crate::locale::chinese();
        let (label,body)=match result{
            Ok(None)=>{self.set_copy_note(String::new());return},
            Ok(Some(info))=>(if zh{"会话已导出"}else{"Chat exported"},info),
            Err(e)=>(if zh{"导出失败"}else{"Export failed"},e),
        };
        self.show_tray_notice(label,&body);
        self.set_copy_note(format!("{label} · {}",body.lines().next().unwrap_or_default()));
    }
    unsafe fn finish_chat_copy(&mut self){
        let result=self.chat_copy.as_ref().and_then(|rx|match rx.try_recv(){Ok(value)=>Some(value),Err(std::sync::mpsc::TryRecvError::Disconnected)=>Some(Err("Markdown worker stopped".into())),Err(_)=>None});
        if let Some(result)=result {
            self.chat_copy=None;
            let result=result.and_then(|text|copy_clipboard(self.bar,&text).map_err(|e|e.to_string()));
            self.set_copy_note(match result{Ok(())=>"Copied Markdown".into(),Err(e)=>format!("Copy failed: {e}")});
        }
        if self.chat_copy.is_none()&&!self.copy_note.is_empty()&&Instant::now()>=self.copy_note_until {
            self.copy_note.clear();let _=InvalidateRect(self.popup,None,false);
        }
    }
    unsafe fn execute_chat_copy(&mut self, owner: HWND, menu: &ChatMenu, action: ChatCopyAction) {
        if self.testing || !menu.enabled(action) { return; }
        if action == ChatCopyAction::Export {
            self.start_chat_export(menu);
        } else if action == ChatCopyAction::Markdown {
            self.start_chat_copy(menu);
        } else if let Some(text) = menu.text(action) {
            match copy_clipboard(owner, &text) {
                Ok(()) => self.set_copy_note("Copied".into()),
                Err(error) => self.set_copy_note(format!("Copy failed: {error}")),
            }
        }
    }

    fn copy_menu(&self, id: String, title: String) -> ChatMenu {
        let remote=self.state.lock().unwrap().remote_codex.rows.iter().any(|r|r.id==id);
        let directory = if !remote && Provider::of(&id) == Provider::Codex {
            data::Store::new(&self.paths).directory(id.strip_prefix("codex:").unwrap_or(&id)).unwrap_or_default()
        } else {
            String::new()
        };
        ChatMenu { remote, id, title, directory, x: 0., y: 0., cursor: 0 }
    }

    fn chat_menu_rect(&self) -> Option<D2D_RECT_F> {
        self.chat_menu.as_ref().map(|menu| rect(menu.x, menu.y, CHAT_MENU_WIDTH, menu.height()))
    }

    unsafe fn open_chat_menu(&mut self,x:f32,y:f32) {
        let (left,top,row_height)=match self.popup_kind {
            Some(Popup::Recent)=>(self.recent_left(),RECENT_TOP as f32,self.recent_row_height() as f32),
            Some(Popup::Fixed)=>(16.,112.,40.),_=>return,
        };
        if x<left||x>self.popup_size[0] as f32-18.||y<top||y>=top+self.list_page_rows() as f32*row_height{return;}
        let Some(&index)=self.chat_filters.get(self.scroll+((y-top)/row_height) as usize) else{return;};
        let row = &self.rows[index];
        let mut menu = self.copy_menu(row.id.clone(), row.label.clone());
        menu.x = x.min(self.popup_size[0] as f32 - CHAT_MENU_WIDTH - 10.).max(10.);
        menu.y = y.min(self.popup_size[1] as f32 - menu.height() - 10.).max(8.);
        self.close_icon_panel();self.close_tag_editor();
        self.chat_menu = Some(menu);
        self.list_pointer=None;self.hover=None;
        if !self.testing {let _=SetFocus(self.popup);}
        let _=InvalidateRect(self.popup,None,false);
    }
    fn chat_menu_hit(&self,x:f32,y:f32)->Option<Hit> {
        let r=self.chat_menu_rect()?;
        if !Self::contains_rect(r,x,y){return Some(Hit::ChatMenuClose);}
        let menu = self.chat_menu.as_ref()?;
        let slot = ((y-r.top-CHAT_MENU_PADDING)/CHAT_MENU_ROW).floor() as isize;
        let action = usize::try_from(slot).ok().and_then(|slot| menu.actions().get(slot)).copied();
        Some(action.filter(|&action| menu.enabled(action)).map_or(Hit::ChatMenuBackground, Hit::ChatCopy))
    }
    unsafe fn draw_chat_menu(&self,hits:&mut Vec<Area>) {
        let Some(menu)=&self.chat_menu else{return;};let r=self.chat_menu_rect().unwrap();let p=&self.painter;
        p.fill(rect(r.left+3.,r.top+4.,CHAT_MENU_WIDTH,menu.height()),0x15191c,8.);p.fill(r,0x20262b,8.);p.border(r,0x4a5861,8.);
        hits.push(Area{hit:Hit::ChatMenuBackground,r});
        for (slot, &action) in menu.actions().iter().enumerate() {
            let y = r.top + CHAT_MENU_PADDING + slot as f32 * CHAT_MENU_ROW;
            let enabled = menu.enabled(action);
            let hit = Hit::ChatCopy(action);
            if enabled {
                hits.push(Area{hit:hit.clone(),r:rect(r.left+5.,y,300.,32.)});
                let selected = match self.hover { Some(Hit::ChatCopy(hovered)) => hovered == action, _ => menu.cursor == slot };
                if selected {p.fill(rect(r.left+5.,y,300.,32.),0x35434d,5.);}
            }
            let color=if enabled{TEXT}else{0x74818a};
            p.border(rect(r.left+16.,y+10.,11.,12.),color,2.);p.border(rect(r.left+20.,y+6.,11.,12.),color,2.);
            p.ui_label(action.label(),rect(r.left+43.,y,258.,32.),12.,color,false);
        }
    }
    unsafe fn chat_menu_key(&mut self,key:u32)->bool {
        let Some(menu)=self.chat_menu.as_mut() else{return false;};
        match key {
            k if k==VK_ESCAPE.0 as u32=>{self.chat_menu=None;}
            k if k==VK_UP.0 as u32||k==VK_DOWN.0 as u32=>{
                let actions = menu.actions();
                let count = actions.len();
                let step = if k == VK_UP.0 as u32 { count-1 } else { 1 };
                for _ in 0..count {
                    menu.cursor = (menu.cursor+step)%count;
                    if menu.enabled(actions[menu.cursor]) { break; }
                }
            }
            k if k==VK_RETURN.0 as u32=>{
                let action = menu.actions()[menu.cursor];
                let _ = self.hit(Hit::ChatCopy(action));
            }
            _=>return true,
        }
        let _=InvalidateRect(self.popup,None,false);true
    }

    fn copy_target_at_bar(&self, window: HWND, x: f32, y: f32) -> Option<(String, String)> {
        let dock = self.bar_host(window)?;
        if self.click_areas(window).iter().rev().find(|area| area.contains(x, y)).is_none_or(|area| area.hit != Hit::Title) {
            return None;
        }
        let previous = self.bar_context.replace(Some(dock));
        let target = self.current_icon_target(&self.snapshot());
        self.bar_context.set(previous);
        target
    }

    unsafe fn open_bar_copy_menu(&mut self, window: HWND, screen: POINT, keyboard: bool) {
        let scale = GetDpiForWindow(window).max(96) as f32 / 96.;
        let mut client = screen;
        let mut anchor = screen;
        if keyboard {
            let Some(title) = self.click_areas(window).iter().find(|area| area.hit == Hit::Title) else { return; };
            client = POINT {
                x: ((title.r.left + title.r.right) * 0.5 * scale) as i32,
                y: ((title.r.top + title.r.bottom) * 0.5 * scale) as i32,
            };
            anchor = client;
            if !ClientToScreen(window, &mut anchor).as_bool() { return; }
        } else if !ScreenToClient(window, &mut client).as_bool() {
            return;
        }
        let Some((id, title)) = self.copy_target_at_bar(window, client.x as f32/scale, client.y as f32/scale) else { return; };
        let menu = self.copy_menu(id, title);
        let Ok(native) = CreatePopupMenu() else { return; };
        for (index, &action) in menu.actions().iter().enumerate() {
            let label = wide_ui(action.label());
            let flags = if menu.enabled(action) { MF_STRING } else { MF_STRING | MF_GRAYED };
            let _ = AppendMenuW(native, flags, index+1, PCWSTR(label.as_ptr()));
        }
        let previous = GetForegroundWindow();
        let _ = SetForegroundWindow(window);
        let picked = TrackPopupMenu(native, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            anchor.x, anchor.y, 0, window, None).0;
        let _ = DestroyMenu(native);
        let _ = PostMessageW(window, WM_NULL, WPARAM(0), LPARAM(0));
        if previous != window && !previous.is_invalid() && GetForegroundWindow() == window {
            let _ = SetForegroundWindow(previous);
        }
        if picked > 0 {
            if let Some(&action) = menu.actions().get(picked as usize - 1) {
                self.execute_chat_copy(window, &menu, action);
            }
        }
    }
}
unsafe fn verify_chat_menu_and_language(app:&mut App,paths:&Paths)->Result<()> {
    app.search.clear();app.search_body=false;app.tag_filters.clear();app.settings.compact_recent=false;
    app.popup(Popup::Recent)?;app.filter_fixed();
    let first=*app.chat_filters.first().ok_or_else(||anyhow::anyhow!("No fixture chats"))?;
    let id=app.rows[first].id.clone();
    let (scroll,cursor,window)=(app.scroll,app.chat_cursor,app.popup);
    app.open_chat_menu(app.recent_left()+60.,RECENT_TOP as f32+20.);
    let menu=app.chat_menu.as_ref().unwrap();assert_eq!(menu.id,id);
    let r=app.chat_menu_rect().unwrap();
    assert_eq!(app.chat_menu_hit(r.left+50.,r.top+20.),Some(Hit::ChatCopy(ChatCopyAction::Id)));
    assert_eq!(app.chat_menu_hit(r.left+50.,r.top+54.),Some(Hit::ChatCopy(ChatCopyAction::Link)));
    assert_eq!(app.chat_menu_hit(r.left+50.,r.top+156.),Some(Hit::ChatMenuBackground));
    let hits=capture(app,Some(Popup::Recent),app.popup_size[0] as u32,app.popup_size[1] as u32,&paths.runtime.join("rust-chat-menu-verification.png"))?;
    assert!(hits.iter().any(|a|a.hit==Hit::ChatCopy(ChatCopyAction::Id)),"Copy menu not rendered");
    app.chat_menu_key(VK_DOWN.0 as u32);assert_eq!(app.chat_menu.as_ref().unwrap().cursor,1);
    // testing=true explicitly skips the real clipboard operation.
    app.chat_menu_key(VK_RETURN.0 as u32);
    assert!(app.chat_menu.is_none());assert_eq!(app.popup,window);assert_eq!(app.popup_kind,Some(Popup::Recent));
    assert_eq!((app.scroll,app.chat_cursor),(scroll,cursor));
    let original_titles:Vec<_>=app.rows.iter().map(|r|r.label.clone()).collect();
    crate::locale::follow(0x804);app.tick();assert_eq!(app.ui_language,0x804);
    assert_eq!(search_cue(1),"搜索会话 / 拼音…");assert_eq!(search_cue(2),"搜索标签 / 拼音…");
    assert_eq!(wide_ui("Copy deeplink"),wide("复制会话链接"));
    app.popup(Popup::Recent)?;
    app.open_chat_menu(app.recent_left()+60.,RECENT_TOP as f32+20.);
    assert!(app.chat_menu.is_some());
    capture(app,Some(Popup::Recent),app.popup_size[0] as u32,app.popup_size[1] as u32,&paths.runtime.join("rust-chat-menu-zh-verification.png"))?;
    app.chat_menu=None;app.popup(Popup::Preferences)?;
    capture(app,Some(Popup::Preferences),app.popup_size[0] as u32,app.popup_size[1] as u32,&paths.runtime.join("rust-preferences-zh-verification.png"))?;
    assert_eq!(original_titles,app.rows.iter().map(|r|r.label.clone()).collect::<Vec<_>>());
    crate::locale::follow(0x409);app.tick();assert_eq!(app.ui_language,0x409);
    assert_eq!(search_cue(1),"Search chats / pinyin…");
    paths.write("rust-context-language-test.json",&json!({"right_click_row_identity":true,"copy_formats":true,"missing_directory_disabled":true,"keyboard_navigation":true,"list_scroll_and_selection_preserved":true,"clipboard_not_modified_in_test":true,"live_zh_en_switch":true,"titles_preserved":true}));
    Ok(())
}
#[cfg(test)] mod chat_copy_tests {
    use super::*;
    #[test] fn copy_formats_preserve_chat_identity_title_and_directory(){
        let menu=ChatMenu{remote:false,id:"chat-id".into(),title:"相机 [联调]".into(),directory:"D:\\project\\相机".into(),x:0.,y:0.,cursor:0};
        assert_eq!(menu.text(ChatCopyAction::Id).unwrap(),"codex:chat-id");
        assert_eq!(menu.text(ChatCopyAction::Link).unwrap(),"codex://threads/chat-id");
        assert!(menu.enabled(ChatCopyAction::Markdown));
        assert_eq!(menu.text(ChatCopyAction::Title).unwrap(),"相机 [联调]");
        assert_eq!(menu.text(ChatCopyAction::Directory).unwrap(),"D:\\project\\相机");
        let prefixed = ChatMenu { id: "codex:chat-id".into(), directory: String::new(), ..menu };
        assert_eq!(prefixed.text(ChatCopyAction::Id).unwrap(), "codex:chat-id");
        assert_eq!(prefixed.text(ChatCopyAction::Link).unwrap(), "codex://threads/chat-id");
        assert!(prefixed.text(ChatCopyAction::Directory).is_none());
        for id in ["claude:local_41d07298-f489-4322-bb27-8cd18b9e0bd4", "antigravity:d4c72595-09df-402a-bf55-38b1bb7e1361"] {
            let external = ChatMenu { remote:false, id: id.into(), title: "本地会话".into(), directory: String::new(), x: 0., y: 0., cursor: 0 };
            assert_eq!(external.enabled(ChatCopyAction::Export),id.starts_with("antigravity:"));
            assert_eq!(external.enabled(ChatCopyAction::Markdown),id.starts_with("antigravity:"));
            assert_eq!(external.text(ChatCopyAction::Id).as_deref(), Some(id));
            assert_eq!(external.text(ChatCopyAction::Title).as_deref(), Some("本地会话"));
        }
    }
}
