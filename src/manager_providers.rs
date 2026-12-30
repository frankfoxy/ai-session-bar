// Antigravity uses its existing desktop index and metrics worker. Codex maintenance
// entries stay in repair::Service, so file actions cannot target another provider.
impl App {
    fn sync_ag_manager(&mut self, live: &crate::Shared) {
        self.rows = live.antigravity.rows.iter().filter(|row| row.parent_id.is_none()).cloned().collect();
        self.antigravity_revision = live.antigravity.revision;
        self.update_ag_list_metrics(live);
    }

    unsafe fn switch_manager_provider(&mut self, provider: Provider) {
        if self.popup_kind != Some(Popup::Repair) || self.manager_provider == provider
            || !self.manager_delete_ids.is_empty() { return; }
        let live = self.snapshot();
        if provider == Provider::Antigravity && !(live.antigravity_enabled && live.antigravity.detected) { return; }
        self.finish_numeric(false);
        self.close_icon_panel();
        self.manager_provider = provider;
        self.manager_selected.clear();
        self.manager_batch_menu = false;
        self.clean_menu = None;
        self.repair_filter = 0;
        self.repair_sort = 0;
        self.repair_ascending = false;
        self.scroll = 0;
        self.manager_query.clear();
        self.copy_note.clear();
        self.hover = None;
        self.hover_card.hide();
        self.popup_hits.clear();
        let _ = SetWindowTextW(self.edit, w!(""));
        if provider == Provider::Antigravity {
            self.sync_ag_manager(&live);
        } else if !self.testing {
            self.repair_service.start(None, active_repair_ids(&live));
        }
        let _ = InvalidateRect(self.popup, None, false);
    }

    fn ag_manager_rows(&self) -> Vec<&Row> {
        let query = self.manager_query.trim();
        let mut matcher = self.manager_matcher.borrow_mut();
        if !query.is_empty() {
            matcher.sync(self.rows.iter().map(|row| (row.id.as_str(), self.catalog.strip(&row.label))));
        }
        let query_lower = query.to_lowercase();
        let mut rows: Vec<_> = self.rows.iter().filter(|row| {
            let matches = match self.repair_filter {
                1 => row.state == "Busy", 2 => row.state == "Waiting", 3 => row.state == "Done",
                4 => row.state == "Failed" || row.state == "Stopped", _ => true,
            };
            matches && (query.is_empty() || matcher.matches(&row.id, query)
                || row.tags.iter().any(|tag| tag.label.to_lowercase().contains(&query_lower)))
        }).collect();
        rows.sort_by(|a,b| {
            let comparison = match self.repair_sort {
                1 => a.disk_bytes.cmp(&b.disk_bytes),
                2 => a.total_seconds.partial_cmp(&b.total_seconds).unwrap_or(std::cmp::Ordering::Equal),
                3 => a.tokens.cmp(&b.tokens),
                _ => a.updated_at.total_cmp(&b.updated_at),
            };
            (if self.repair_ascending { comparison } else { comparison.reverse() }).then_with(|| a.id.cmp(&b.id))
        });
        rows
    }

    fn manager_row_count(&self) -> usize {
        if self.manager_provider == Provider::Antigravity { self.ag_manager_rows().len() }
        else { self.repair_rows().len() }
    }

    unsafe fn draw_ag_manager(&self, live: &crate::Shared, width: f32, height: f32, hits: &mut Vec<Area>) {
        let p=&self.painter;
        let zh=crate::locale::chinese();
        let labels=if zh { ["全部","运行中","等待输入","已完成","失败 / 停止"] }
            else { ["All","Busy","Needs input","Done","Failed / stopped"] };
        for (i,label) in labels.iter().enumerate() {
            let x=318.+i as f32*105.;
            let r=rect(x,48.,99.,30.);
            let active=self.repair_filter==i;
            p.fill(r,if active {0x304b48} else {0x29383e},5.);
            p.label(label,rect(x+9.,48.,90.,30.),11.,if active {GREEN} else {TEXT},false);
            hits.push(Area{hit:Hit::RepairFilter(i),r});
        }
        let rows=self.ag_manager_rows();
        let top=self.scroll.min(rows.len().saturating_sub(MANAGER_PAGE));
        let summary=if !self.copy_note.is_empty() {self.copy_note.clone()}
            else if !live.antigravity.available {if zh {"正在读取 Antigravity 会话索引…"} else {"Reading Antigravity chat index…"}.into()}
            else if zh {format!("显示 {} / {} 个会话",rows.len(),self.rows.len())}
            else {format!("Showing {} of {} chats",rows.len(),self.rows.len())};
        p.label(&summary,rect(18.,87.,width-40.,30.),11.,MUTED,false);
        p.fill(rect(14.,126.,width-28.,30.),0x304149,4.);
        for (x,label) in [(25.,if zh {"会话"}else{"Chat"}),(350.,if zh {"项目"}else{"Project"}),(467.,if zh {"状态"}else{"Status"})] {
            p.label(label,rect(x,126.,100.,30.),11.,TEXT,false);
        }
        for (sort,x,w,label) in [(0,540.,112.,if zh {"最近使用"}else{"Last used"}),
            (1,657.,95.,if zh {"磁盘占用"}else{"Disk size"}),(2,757.,102.,if zh {"模型耗时"}else{"Model time"}),
            (3,866.,104.,if zh {"累计 Token"}else{"Total tokens"})] {
            let r=rect(x-4.,129.,w,24.);
            let active=self.repair_sort==sort;
            if active {p.fill(r,0x31584e,4.);}
            let suffix=if !active {""}else if self.repair_ascending {" ↑"}else{" ↓"};
            p.label(&format!("{label}{suffix}"),rect(x,126.,w-5.,30.),10.,if active{GREEN}else{TEXT},false);
            hits.push(Area{hit:Hit::RepairSort(sort),r});
        }
        for (n,row) in rows.iter().skip(top).take(MANAGER_PAGE).enumerate() {
            let y=MANAGER_TOP+n as f32*MANAGER_ROW;
            p.fill(rect(14.,y,width-28.,39.),PANEL,5.);
            let icon_r=rect(22.,y+7.,27.,25.);
            let icon=self.session_icon(&row.id,&row.label);
            p.fill(icon_r,0x303b43,5.);
            p.label(if icon.is_empty() {"+"}else{&icon},rect(26.,y+4.,24.,30.),15.,TEXT,true);
            hits.push(Area{hit:Hit::ChatIcon(row.id.clone()),r:icon_r});
            let title=self.catalog.strip(&row.label);
            let ranges=if self.manager_query.is_empty(){Vec::new()}else{self.manager_matcher.borrow().highlight(&row.id,title,&self.manager_query)};
            p.highlighted_title_sized(title,rect(55.,y+3.,240.,32.),&ranges,false,11.);
            p.source_badge(Provider::Antigravity,rect(308.,y+8.,24.,24.),320.,SourceBadgeStyle::Standard);
            hits.push(Area{hit:Hit::ManagerRow(row.id.clone()),r:rect(53.,y,284.,39.)});
            if let Some(tag)=row.tags.iter().find(|t|t.kind==crate::tags::Kind::Project) {
                p.label(&tag.label,rect(350.,y+4.,110.,31.),10.,TEXT,false);
            }
            p.status_icon(row,483.,y+20.);
            let used=chrono::DateTime::from_timestamp(row.updated_at as i64,0).filter(|_|row.updated_at>0.)
                .map(|t|t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string()).unwrap_or_else(||"—".into());
            let size=row.disk_bytes.map(|n|format!("{:.2} MiB",n as f64/1048576.)).unwrap_or_else(||"—".into());
            for (x,w,text) in [(540.,110.,used),(657.,94.,size),(757.,98.,row.total_seconds.map(data::duration).unwrap_or_else(||"—".into())),
                (866.,100.,data::compact(row.tokens))] {
                p.label(&text,rect(x,y+4.,w,31.),10.,MUTED,false);
            }
            for (x,w,label,hit) in [(width-198.,85.,if zh{"复制 ID"}else{"Copy ID"},Hit::ManagerCopyId(row.id.clone())),
                (width-106.,86.,if zh{"打开会话"}else{"Open chat"},Hit::ManagerOpenAg(row.id.clone()))] {
                let r=rect(x,y+5.,w,29.);p.fill(r,0x30444e,5.);
                p.label(label,rect(x+10.,y+5.,w-12.,29.),10.,NEW_RESULT,false);
                hits.push(Area{hit,r});
            }
        }
        if rows.len()>MANAGER_PAGE {
            let track=(MANAGER_ROW*MANAGER_PAGE as f32).min(height-MANAGER_TOP-12.);
            let thumb=(track*MANAGER_PAGE as f32/rows.len() as f32).max(16.);
            let y=MANAGER_TOP+(track-thumb)*top as f32/(rows.len()-MANAGER_PAGE) as f32;
            p.fill(rect(width-8.,y,3.,thumb),0x7892a1,2.);
        }
    }
}
